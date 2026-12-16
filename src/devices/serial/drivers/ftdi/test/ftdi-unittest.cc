// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "ftdi.h"

#include <endian.h>
#include <fidl/fuchsia.hardware.ftdi/cpp/wire.h>
#include <fidl/fuchsia.hardware.i2c.businfo/cpp/fidl.h>
#include <fidl/fuchsia.hardware.i2cimpl/cpp/driver/wire.h>
#include <fidl/fuchsia.hardware.serial/cpp/wire.h>
#include <fidl/fuchsia.hardware.serialimpl/cpp/driver/wire.h>
#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.request/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <fidl/fuchsia.io/cpp/wire.h>
#include <fuchsia/hardware/usb/cpp/banjo.h>
#include <lib/driver/compat/cpp/banjo_server.h>
#include <lib/driver/compat/cpp/device_server.h>
#include <lib/driver/metadata/cpp/metadata.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
#include <lib/fit/result.h>
#include <lib/stdcompat/span.h>
#include <lib/sync/cpp/completion.h>
#include <zircon/compiler.h>
#include <zircon/errors.h>
#include <zircon/status.h>
#include <zircon/types.h>

#include <algorithm>
#include <array>
#include <atomic>
#include <condition_variable>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <deque>
#include <map>
#include <memory>
#include <mutex>
#include <optional>
#include <string>
#include <thread>
#include <tuple>
#include <unordered_map>
#include <utility>
#include <variant>
#include <vector>

#include <gtest/gtest.h>
#include <usb/descriptors.h>

#include "src/devices/usb/lib/usb-endpoint/testing/fake-usb-endpoint-server.h"
#include "src/lib/testing/predicates/status.h"

namespace ftdi_serial {
namespace {

namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace fendpoint = fuchsia_hardware_usb_endpoint;
namespace frequest = fuchsia_hardware_usb_request;

// Spans several write requests but fits in the first batch, so every request is queued directly
// by Write() and none is refilled from WriteComplete().
constexpr size_t kWriteSize = 2 * kUsbBufSize + 904;
static_assert(kWriteSize > kUsbBufSize);
static_assert(kWriteSize <= kWriteReqCount * kUsbBufSize);
constexpr size_t kExpectedWriteRequests = (kWriteSize + kUsbBufSize - 1) / kUsbBufSize;

constexpr uint8_t kBulkInAddr = fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn) | 1;
constexpr uint8_t kBulkOutAddr = fidl::ToUnderlying(fdescriptor::EndpointDirection::kOut) | 2;

std::vector<uint8_t> MakePattern(size_t length, uint8_t seed = 0, uint8_t stride = 1) {
  std::vector<uint8_t> data(length);
  for (size_t i = 0; i < length; ++i) {
    data[i] = static_cast<uint8_t>(seed + (i * stride));
  }
  return data;
}

std::vector<uint8_t> MakeFtdiPacket(cpp20::span<const uint8_t> payload) {
  std::vector<uint8_t> packet;
  packet.reserve(kFtdiStatusSize + payload.size());
  packet.push_back(0x01);  // Modem status byte 0.
  packet.push_back(0x60);  // Line status byte 1.
  packet.insert(packet.end(), payload.begin(), payload.end());
  return packet;
}

std::vector<uint8_t> MakeDescriptors(uint8_t interface_number, bool include_bulk_in,
                                     bool include_bulk_out) {
  std::vector<uint8_t> bytes;
  auto append = [&](const auto& desc) {
    const auto* ptr = reinterpret_cast<const uint8_t*>(&desc);
    bytes.insert(bytes.end(), ptr, ptr + sizeof(desc));
  };

  usb_interface_descriptor_t interface = {
      .b_length = sizeof(usb_interface_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = interface_number,
      .b_alternate_setting = 0,
      .b_num_endpoints =
          static_cast<uint8_t>((include_bulk_in ? 1 : 0) + (include_bulk_out ? 1 : 0)),
      .b_interface_class = 0xFF,
      .b_interface_sub_class = 0xFF,
      .b_interface_protocol = 0xFF,
      .i_interface = 0,
  };
  append(interface);

  if (include_bulk_in) {
    usb_endpoint_descriptor_t bulk_in = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = kBulkInAddr,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = htole16(512),
        .b_interval = 0,
    };
    append(bulk_in);
  }

  if (include_bulk_out) {
    usb_endpoint_descriptor_t bulk_out = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = kBulkOutAddr,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = htole16(512),
        .b_interval = 0,
    };
    append(bulk_out);
  }

  return bytes;
}

// Thread-safe shared state for Banjo FakeUsb (descriptors and EP0 control transfers only).
class FakeUsbState {
 public:
  struct ControlOutCall {
    uint8_t request_type;
    uint8_t request;
    uint16_t value;
    uint16_t index;
  };

  FakeUsbState() : descriptors_(MakeDescriptors(0, true, true)) {}

  void SetDescriptors(std::vector<uint8_t> descriptors) {
    std::scoped_lock lock(mutex_);
    descriptors_ = std::move(descriptors);
  }

  void SetControlOutStatus(uint8_t request, zx_status_t status) {
    std::scoped_lock lock(mutex_);
    control_out_status_[request] = status;
  }

  void SetResetEndpointStatus(zx_status_t status) {
    std::scoped_lock lock(mutex_);
    reset_endpoint_status_ = status;
  }

  zx_status_t OnResetEndpoint(uint8_t ep_address) {
    std::scoped_lock lock(mutex_);
    reset_endpoint_calls_.push_back(ep_address);
    reset_endpoint_cv_.notify_all();
    return reset_endpoint_status_;
  }

  std::vector<uint8_t> TakeResetEndpointCalls() {
    std::scoped_lock lock(mutex_);
    return std::exchange(reset_endpoint_calls_, {});
  }

  void WaitForResetEndpointCalls(size_t count) {
    std::unique_lock lock(mutex_);
    reset_endpoint_cv_.wait(lock, [&] { return reset_endpoint_calls_.size() >= count; });
  }

  void SetControlOutGate(uint8_t request, std::function<void()> gate) {
    std::scoped_lock lock(mutex_);
    if (gate) {
      control_out_gates_[request] = std::move(gate);
    } else {
      control_out_gates_.erase(request);
    }
  }

  std::vector<ControlOutCall> TakeControlOutCalls() {
    std::scoped_lock lock(mutex_);
    return std::exchange(control_out_calls_, {});
  }

  void WaitForControlOutCalls(size_t count) {
    std::unique_lock lock(mutex_);
    control_out_cv_.wait(lock, [&] { return control_out_calls_.size() >= count; });
  }

  zx_status_t OnControlOut(uint8_t request_type, uint8_t request, uint16_t value, uint16_t index) {
    std::function<void()> gate;
    {
      std::scoped_lock lock(mutex_);
      control_out_calls_.push_back(
          {.request_type = request_type, .request = request, .value = value, .index = index});
      control_out_cv_.notify_all();
      if (auto git = control_out_gates_.find(request); git != control_out_gates_.end()) {
        gate = git->second;
      }
    }
    if (gate) {
      gate();
    }
    std::scoped_lock lock(mutex_);
    auto it = control_out_status_.find(request);
    return it != control_out_status_.end() ? it->second : ZX_OK;
  }

  size_t GetDescriptorsLength() {
    std::scoped_lock lock(mutex_);
    return descriptors_.size();
  }

  void GetDescriptors(uint8_t* out_descs_buffer, size_t descs_size, size_t* out_descs_actual) {
    std::scoped_lock lock(mutex_);
    *out_descs_actual = std::min(descs_size, descriptors_.size());
    std::memcpy(out_descs_buffer, descriptors_.data(), *out_descs_actual);
  }

  void RecordBanjoRequestQueue() {
    banjo_request_queue_count_.fetch_add(1, std::memory_order_relaxed);
  }
  void RecordBanjoCancelAll() { banjo_cancel_all_count_.fetch_add(1, std::memory_order_relaxed); }
  void RecordBanjoGetRequestSize() {
    banjo_get_request_size_count_.fetch_add(1, std::memory_order_relaxed);
  }

  size_t banjo_request_queue_count() const {
    return banjo_request_queue_count_.load(std::memory_order_relaxed);
  }
  size_t banjo_cancel_all_count() const {
    return banjo_cancel_all_count_.load(std::memory_order_relaxed);
  }
  size_t banjo_get_request_size_count() const {
    return banjo_get_request_size_count_.load(std::memory_order_relaxed);
  }

 private:
  std::mutex mutex_;
  std::condition_variable control_out_cv_;
  std::condition_variable reset_endpoint_cv_;
  std::vector<uint8_t> descriptors_;
  zx_status_t reset_endpoint_status_ = ZX_OK;
  std::vector<uint8_t> reset_endpoint_calls_;
  std::unordered_map<uint8_t, zx_status_t> control_out_status_;
  std::unordered_map<uint8_t, std::function<void()>> control_out_gates_;
  std::vector<ControlOutCall> control_out_calls_;
  std::atomic<size_t> banjo_request_queue_count_{0};
  std::atomic<size_t> banjo_cancel_all_count_{0};
  std::atomic<size_t> banjo_get_request_size_count_{0};
};

void AssertZeroBanjoDataPathCalls(const FakeUsbState& state) {
  EXPECT_EQ(state.banjo_request_queue_count(), 0u);
  EXPECT_EQ(state.banjo_cancel_all_count(), 0u);
  EXPECT_EQ(state.banjo_get_request_size_count(), 0u);
}

// Banjo USB parent fake: serves descriptors and EP0 control transfers only.
// Legacy Banjo data-path ops (UsbRequestQueue, UsbCancelAll, UsbGetRequestSize) must never be
// called after the FIDL Endpoint migration.
class FakeUsb : public ddk::UsbProtocol<FakeUsb> {
 public:
  std::shared_ptr<FakeUsbState> state() const { return state_; }

  compat::DeviceServer::BanjoConfig GetBanjoConfig() {
    compat::DeviceServer::BanjoConfig config{.default_proto_id = ZX_PROTOCOL_USB};
    config.callbacks[ZX_PROTOCOL_USB] = banjo_server_.callback();
    return config;
  }

  zx_status_t UsbControlIn(uint8_t request_type, uint8_t request, uint16_t value, uint16_t index,
                           int64_t timeout, uint8_t* out_read_buffer, size_t read_size,
                           size_t* out_read_actual) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  zx_status_t UsbControlOut(uint8_t request_type, uint8_t request, uint16_t value, uint16_t index,
                            int64_t timeout, const uint8_t* write_buffer, size_t write_size) {
    return state_->OnControlOut(request_type, request, value, index);
  }

  void UsbRequestQueue(usb_request_t* request, const usb_request_complete_callback_t* completion) {
    state_->RecordBanjoRequestQueue();
    ADD_FAILURE() << "Legacy Banjo UsbRequestQueue must not be called";
  }

  usb_speed_t UsbGetSpeed() { return USB_SPEED_HIGH; }

  zx_status_t UsbSetInterface(uint8_t interface_number, uint8_t alt_setting) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  uint8_t UsbGetConfiguration() { return 0; }

  zx_status_t UsbSetConfiguration(uint8_t configuration) { return ZX_ERR_NOT_SUPPORTED; }

  zx_status_t UsbEnableEndpoint(const usb_endpoint_descriptor_t* ep_desc,
                                const usb_ss_ep_comp_descriptor_t* ss_com_desc, bool enable) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  zx_status_t UsbResetEndpoint(uint8_t ep_address) { return state_->OnResetEndpoint(ep_address); }

  zx_status_t UsbResetDevice() { return ZX_ERR_NOT_SUPPORTED; }

  size_t UsbGetMaxTransferSize(uint8_t ep_address) { return 0; }

  uint32_t UsbGetDeviceId() { return 0; }

  void UsbGetDeviceDescriptor(usb_device_descriptor_t* out_desc) {}

  zx_status_t UsbGetConfigurationDescriptorLength(uint8_t configuration, size_t* out_length) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  zx_status_t UsbGetConfigurationDescriptor(uint8_t configuration, uint8_t* out_desc_buffer,
                                            size_t desc_size, size_t* out_desc_actual) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  size_t UsbGetDescriptorsLength() { return state_->GetDescriptorsLength(); }

  void UsbGetDescriptors(uint8_t* out_descs_buffer, size_t descs_size, size_t* out_descs_actual) {
    state_->GetDescriptors(out_descs_buffer, descs_size, out_descs_actual);
  }

  zx_status_t UsbGetStringDescriptor(uint8_t desc_id, uint16_t lang_id, uint16_t* out_lang_id,
                                     uint8_t* out_string_buffer, size_t string_size,
                                     size_t* out_string_actual) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  zx_status_t UsbCancelAll(uint8_t ep_address) {
    state_->RecordBanjoCancelAll();
    ADD_FAILURE() << "Legacy Banjo UsbCancelAll must not be called";
    return ZX_ERR_NOT_SUPPORTED;
  }

  // NOLINTNEXTLINE(readability-convert-member-functions-to-static)
  uint64_t UsbGetCurrentFrame() { return 0; }

  size_t UsbGetRequestSize() {
    state_->RecordBanjoGetRequestSize();
    ADD_FAILURE() << "Legacy Banjo UsbGetRequestSize must not be called";
    return 0;
  }

 private:
  compat::BanjoServer banjo_server_{ZX_PROTOCOL_USB, this, &usb_protocol_ops_};
  std::shared_ptr<FakeUsbState> state_ = std::make_shared<FakeUsbState>();
};

struct BatchCompletionSpec {
  zx_status_t status = ZX_OK;
  std::variant<size_t, std::vector<uint8_t>> actual_or_data = size_t{0};
  std::optional<size_t> override_transfer_size;
  bool clear_request_data = false;
  bool unset_request_data = false;
  bool omit_request = false;
  bool duplicate_region = false;
  std::optional<uint64_t> override_vmo_id;
  std::optional<uint64_t> override_region_offset;
};

class CustomFakeEndpoint : public fake_usb_endpoint::FakeEndpoint {
 public:
  ~CustomFakeEndpoint() override {
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> local_binding;
    {
      std::scoped_lock lock(lock_);
      local_binding = std::move(binding_ref_);
      binding_ref_.reset();
      deferred_cancel_completions_.clear();
    }
    if (local_binding.has_value()) {
      local_binding->Unbind();
    }
  }

  void Connect(async_dispatcher_t* dispatcher,
               fidl::ServerEnd<fendpoint::Endpoint> server) override {
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> old_binding;
    {
      std::scoped_lock lock(lock_);
      old_binding = std::move(binding_ref_);
      std::shared_ptr<UnbindState> unbind_state = unbind_state_;
      binding_ref_.emplace(fidl::BindServer(dispatcher, std::move(server), this,
                                            [unbind_state](CustomFakeEndpoint*, fidl::UnbindInfo,
                                                           fidl::ServerEnd<fendpoint::Endpoint>) {
                                              {
                                                std::scoped_lock ulock(unbind_state->mutex);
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
    {
      std::scoped_lock lock(lock_);
      queue_in_progress_ = true;
    }
    FakeEndpoint::QueueRequests(request, completer);
    {
      std::scoped_lock lock(lock_);
      total_queued_count_ += batch_size;
      queue_in_progress_ = false;
    }
    cv_.notify_all();
  }

  void CancelAll(CancelAllCompleter::Sync& completer) override {
    std::optional<zx_status_t> injected_error;
    bool defer_completions = false;
    std::vector<fendpoint::Completion> completions;
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> local_binding;
    {
      std::scoped_lock lock(lock_);
      injected_error = cancel_all_error_;
      defer_completions = defer_cancel_completions_;
      if (injected_error.has_value()) {
        if (clear_requests_on_cancel_error_) {
          requests_.clear();
        }
      } else if (defer_completions) {
        std::vector<fendpoint::Completion> canceled = CancelAllLocked(/*is_disable=*/false);
        for (auto& completion : canceled) {
          deferred_cancel_completions_.push_back(std::move(completion));
        }
      } else {
        local_binding = binding_ref_;
        completions = CancelAllLocked(/*is_disable=*/false);
      }
      cancel_all_count_++;
    }

    if (!completions.empty() && local_binding.has_value()) {
      std::ignore = fidl::SendEvent(*local_binding)->OnCompletion(std::move(completions));
    }
    cv_.notify_all();

    if (injected_error.has_value()) {
      completer.Reply(fit::as_error(*injected_error));
      return;
    }
    completer.Reply(fit::ok());
  }

  void FlushDeferredCancelCompletions(
      std::optional<size_t> max_count = std::nullopt,
      std::optional<zx_status_t> first_status_override = std::nullopt) {
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> local_binding;
    std::vector<fendpoint::Completion> to_send;
    {
      std::scoped_lock lock(lock_);
      local_binding = binding_ref_;
      const size_t count = std::min(max_count.value_or(deferred_cancel_completions_.size()),
                                    deferred_cancel_completions_.size());
      to_send.reserve(count);
      for (size_t i = 0; i < count; ++i) {
        if (i == 0 && first_status_override.has_value()) {
          deferred_cancel_completions_.front().status(*first_status_override);
        }
        to_send.push_back(std::move(deferred_cancel_completions_.front()));
        deferred_cancel_completions_.pop_front();
      }
    }
    if (!to_send.empty() && local_binding.has_value()) {
      std::ignore = fidl::SendEvent(*local_binding)->OnCompletion(std::move(to_send));
    }
  }

  void RegisterVmos(RegisterVmosRequest& request, RegisterVmosCompleter::Sync& completer) override {
    {
      std::scoped_lock lock(lock_);
      if (max_registered_vmos_.has_value() && request.vmo_ids().size() > *max_registered_vmos_) {
        request.vmo_ids().resize(*max_registered_vmos_);
      }
    }
    FakeEndpoint::RegisterVmos(request, completer);
  }

  void CompleteBatch(std::vector<BatchCompletionSpec> specs) {
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> local_binding;
    std::vector<fendpoint::Completion> completions;
    completions.reserve(specs.size());
    {
      std::scoped_lock lock(lock_);
      local_binding = binding_ref_;
      for (BatchCompletionSpec& spec : specs) {
        if (spec.omit_request) {
          completions.emplace_back(
              std::move(fendpoint::Completion()
                            .status(spec.status)
                            .transfer_size(
                                std::holds_alternative<size_t>(spec.actual_or_data)
                                    ? std::get<size_t>(spec.actual_or_data)
                                    : std::get<std::vector<uint8_t>>(spec.actual_or_data).size())));
          continue;
        }
        std::optional<fendpoint::Completion> completion =
            RequestCompleteLocked(spec.status, std::move(spec.actual_or_data));
        if (!completion.has_value()) {
          continue;
        }
        if (spec.override_transfer_size.has_value()) {
          completion->transfer_size(spec.override_transfer_size);
        }
        if (auto& req = completion->request(); req.has_value()) {
          if (spec.unset_request_data) {
            req->data().reset();
          } else if (spec.clear_request_data) {
            req->data(std::vector<frequest::BufferRegion>{});
          } else if (auto& regions = req->data(); regions.has_value() && !regions->empty()) {
            if (spec.duplicate_region) {
              auto region_copy = regions->at(0);
              regions->push_back(std::move(region_copy));
            }
            if (spec.override_vmo_id.has_value()) {
              regions->at(0).vmo_id(spec.override_vmo_id);
            }
            if (spec.override_region_offset.has_value()) {
              regions->at(0).offset(spec.override_region_offset);
            }
          }
        }
        completions.emplace_back(std::move(*completion));
      }
    }
    if (!completions.empty() && local_binding.has_value()) {
      std::ignore = fidl::SendEvent(*local_binding)->OnCompletion(std::move(completions));
    }
  }

  void CompleteBackRequest(zx_status_t status = ZX_OK, size_t transfer_size = 0) {
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> local_binding;
    std::vector<fendpoint::Completion> completions;
    {
      std::scoped_lock lock(lock_);
      local_binding = binding_ref_;
      if (!requests_.empty()) {
        frequest::Request req = std::move(requests_.back());
        requests_.pop_back();
        fendpoint::Completion completion;
        completion.request(std::move(req)).status(status).transfer_size(transfer_size);
        completions.emplace_back(std::move(completion));
      }
    }
    if (!completions.empty() && local_binding.has_value()) {
      std::ignore = fidl::SendEvent(*local_binding)->OnCompletion(std::move(completions));
    }
  }

  void SendCompletionWithoutRequest(zx_status_t status = ZX_OK, size_t transfer_size = 16) {
    fendpoint::Completion completion;
    completion.status(status).transfer_size(transfer_size);
    SendFakeCompletion(std::move(completion));
  }

  void SendCompletionWithVmoId(uint64_t vmo_id, zx_status_t status = ZX_OK,
                               size_t transfer_size = 0) {
    std::vector<frequest::BufferRegion> regions;
    frequest::BufferRegion region;
    region.vmo_id(vmo_id).offset(0).size(transfer_size);
    regions.emplace_back(std::move(region));
    frequest::Request req;
    req.data(std::move(regions));
    fendpoint::Completion completion;
    completion.request(std::move(req)).status(status).transfer_size(transfer_size);
    SendFakeCompletion(std::move(completion));
  }

  void SendFakeCompletion(fendpoint::Completion completion) {
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> local_binding;
    {
      std::scoped_lock lock(lock_);
      local_binding = binding_ref_;
    }
    if (!local_binding.has_value()) {
      return;
    }
    std::vector<fendpoint::Completion> completions;
    completions.emplace_back(std::move(completion));
    std::ignore = fidl::SendEvent(*local_binding)->OnCompletion(std::move(completions));
  }

  zx::result<std::vector<uint8_t>> ReadPendingRequestDataAt(size_t index) {
    std::scoped_lock lock(lock_);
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
    zx::result<frequest::BufferRegion> region = PendingRequestSingleRegionAt(index);
    if (region.is_error()) {
      return region.take_error();
    }
    if (!region->size().has_value()) {
      return zx::error(ZX_ERR_IO_INVALID);
    }
    return zx::ok(*region->size());
  }

  zx::result<uint64_t> PendingRequestOffsetAt(size_t index) {
    zx::result<frequest::BufferRegion> region = PendingRequestSingleRegionAt(index);
    if (region.is_error()) {
      return region.take_error();
    }
    if (!region->offset().has_value()) {
      return zx::error(ZX_ERR_IO_INVALID);
    }
    return zx::ok(*region->offset());
  }

  zx::result<uint64_t> PendingRequestVmoIdAt(size_t index) {
    zx::result<frequest::BufferRegion> region = PendingRequestSingleRegionAt(index);
    if (region.is_error()) {
      return region.take_error();
    }
    if (!region->vmo_id().has_value()) {
      return zx::error(ZX_ERR_IO_INVALID);
    }
    return zx::ok(*region->vmo_id());
  }

  void set_max_registered_vmos(std::optional<size_t> max_vmos) {
    std::scoped_lock lock(lock_);
    max_registered_vmos_ = max_vmos;
  }

  void set_cancel_all_error(std::optional<zx_status_t> status, bool clear_requests = true) {
    std::scoped_lock lock(lock_);
    cancel_all_error_ = status;
    clear_requests_on_cancel_error_ = clear_requests;
  }

  void set_defer_cancel_completions(bool defer) {
    std::scoped_lock lock(lock_);
    defer_cancel_completions_ = defer;
  }

  size_t RegisteredVmoCount() {
    std::scoped_lock lock(lock_);
    return vmos_.size();
  }

  size_t TotalQueuedCount() {
    std::scoped_lock lock(lock_);
    return total_queued_count_;
  }

  size_t CancelAllCount() {
    std::scoped_lock lock(lock_);
    return cancel_all_count_;
  }

  size_t ConnectCount() {
    std::scoped_lock lock(lock_);
    return connect_count_;
  }

  size_t DeferredCancelCompletionCount() {
    std::scoped_lock lock(lock_);
    return deferred_cancel_completions_.size();
  }

  void WaitForPendingRequests(size_t min_pending) {
    std::unique_lock lock(lock_);
    cv_.wait(lock, [&] __TA_REQUIRES(lock_) {
      return !queue_in_progress_ && requests_.size() >= min_pending;
    });
  }

  void WaitForTotalQueued(size_t min_total) {
    std::unique_lock lock(lock_);
    cv_.wait(lock, [&] __TA_REQUIRES(lock_) {
      return !queue_in_progress_ && total_queued_count_ >= min_total;
    });
  }

  void WaitForCancelAll(size_t min_cancels) {
    std::unique_lock lock(lock_);
    cv_.wait(lock, [&] __TA_REQUIRES(lock_) { return cancel_all_count_ >= min_cancels; });
  }

  void WaitForUnbind(size_t min_unbinds = 1) {
    std::unique_lock lock(unbind_state_->mutex);
    unbind_state_->cv.wait(lock, [&] { return unbind_state_->unbind_count >= min_unbinds; });
  }

 private:
  zx::result<frequest::BufferRegion> PendingRequestSingleRegionAt(size_t index) {
    std::scoped_lock lock(lock_);
    if (index >= requests_.size()) {
      return zx::error(ZX_ERR_OUT_OF_RANGE);
    }
    const auto& regions = requests_[index].data();
    if (!regions.has_value() || regions->size() != 1) {
      return zx::error(ZX_ERR_IO_INVALID);
    }
    return zx::ok(regions->at(0));
  }

  struct UnbindState {
    std::mutex mutex;
    std::condition_variable cv;
    size_t unbind_count = 0;
  };

  std::shared_ptr<UnbindState> unbind_state_ = std::make_shared<UnbindState>();
  std::condition_variable cv_;
  bool queue_in_progress_ __TA_GUARDED(lock_) = false;
  size_t total_queued_count_ __TA_GUARDED(lock_) = 0;
  size_t cancel_all_count_ __TA_GUARDED(lock_) = 0;
  size_t connect_count_ __TA_GUARDED(lock_) = 0;
  std::optional<size_t> max_registered_vmos_ __TA_GUARDED(lock_);
  std::optional<zx_status_t> cancel_all_error_ __TA_GUARDED(lock_);
  bool clear_requests_on_cancel_error_ __TA_GUARDED(lock_) = true;
  bool defer_cancel_completions_ __TA_GUARDED(lock_) = false;
  std::deque<fendpoint::Completion> deferred_cancel_completions_ __TA_GUARDED(lock_);
};

class CustomUsbFidlProvider
    : public fake_usb_endpoint::FakeUsbFidlProvider<fuchsia_hardware_usb::Usb, CustomFakeEndpoint> {
 public:
  using Base =
      fake_usb_endpoint::FakeUsbFidlProvider<fuchsia_hardware_usb::Usb, CustomFakeEndpoint>;
  using Base::Base;

  void ConnectToEndpoint(
      fidl::Request<fuchsia_hardware_usb::Usb::ConnectToEndpoint>& request,
      fidl::internal::NaturalCompleter<fuchsia_hardware_usb::Usb::ConnectToEndpoint>::Sync&
          completer) override {
    std::optional<zx_status_t> err;
    {
      std::scoped_lock lock(custom_lock_);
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

  void set_connect_error(uint8_t ep_addr, zx_status_t status) {
    std::scoped_lock lock(custom_lock_);
    connect_errors_[ep_addr] = status;
  }

 private:
  std::mutex custom_lock_;
  std::map<uint8_t, zx_status_t> connect_errors_ __TA_GUARDED(custom_lock_);
};

class FtdiTestEnvironment : public fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    async_dispatcher_t* dispatcher = fdf::Dispatcher::GetCurrent()->async_dispatcher();
    if (serve_usb_protocol_) {
      device_server_.Initialize(component::kDefaultInstance, std::nullopt,
                                fake_usb_.GetBanjoConfig());
    } else {
      device_server_.Initialize(component::kDefaultInstance);
    }
    const zx_status_t status = device_server_.Serve(dispatcher, &to_driver_vfs);
    if (status != ZX_OK) {
      return zx::error(status);
    }
    if (serve_usb_service_) {
      zx::result<> usb_result = to_driver_vfs.AddService<fuchsia_hardware_usb::UsbService>(
          fuchsia_hardware_usb::UsbService::InstanceHandler({
              .device = usb_fidl_bindings_.CreateHandler(&usb_fidl_provider_, dispatcher,
                                                         fidl::kIgnoreBindingClosure),
          }));
      if (usb_result.is_error()) {
        return usb_result.take_error();
      }
    }
    return zx::ok();
  }

  void set_serve_usb_protocol(bool serve) { serve_usb_protocol_ = serve; }
  void set_serve_usb_service(bool serve) { serve_usb_service_ = serve; }
  FakeUsb& fake_usb() { return fake_usb_; }
  CustomUsbFidlProvider& usb_fidl() { return usb_fidl_provider_; }

 private:
  // Declare server implementations before their FIDL bindings and DeviceServer so bindings tear
  // down first in reverse destruction order.
  bool serve_usb_protocol_ = true;
  bool serve_usb_service_ = true;
  FakeUsb fake_usb_;
  CustomUsbFidlProvider usb_fidl_provider_{fdf::Dispatcher::GetCurrent()->async_dispatcher()};
  fidl::ServerBindingGroup<fuchsia_hardware_usb::Usb> usb_fidl_bindings_;
  compat::DeviceServer device_server_;
};

class FixtureConfig final {
 public:
  using DriverType = FtdiDevice;
  using EnvironmentType = FtdiTestEnvironment;
};

CustomFakeEndpoint* GetFakeEndpoint(fdf_testing::BackgroundDriverTest<FixtureConfig>& driver_test,
                                    uint8_t ep_addr) {
  CustomFakeEndpoint* ep = nullptr;
  driver_test.RunInEnvironmentTypeContext(
      [&](FtdiTestEnvironment& env) { ep = &env.usb_fidl().fake_endpoint(ep_addr); });
  return ep;
}

zx_status_t DoSyncWrite(fdf::WireSyncClient<fuchsia_hardware_serialimpl::Device>& client,
                        cpp20::span<uint8_t> data) {
  fdf::Arena arena('TEST');
  auto result = client.buffer(arena)->Write(
      fidl::VectorView<uint8_t>::FromExternal(data.data(), data.size()));
  if (!result.ok()) {
    return result.status();
  }
  if (result->is_error()) {
    return result->error_value();
  }
  return ZX_OK;
}

zx::result<std::vector<uint8_t>> DoSyncRead(
    fdf::WireSyncClient<fuchsia_hardware_serialimpl::Device>& client) {
  fdf::Arena arena('TEST');
  auto result = client.buffer(arena)->Read();
  if (!result.ok()) {
    return zx::error(result.status());
  }
  if (result->is_error()) {
    return zx::error(result->error_value());
  }
  const auto data = result->value()->data.get();
  return zx::ok(std::vector<uint8_t>(data.begin(), data.end()));
}

zx_status_t DoSyncConfig(fdf::WireSyncClient<fuchsia_hardware_serialimpl::Device>& client,
                         uint32_t baud_rate, uint32_t flags = 0) {
  fdf::Arena arena('TEST');
  auto result = client.buffer(arena)->Config(baud_rate, flags);
  if (!result.ok()) {
    return result.status();
  }
  if (result->is_error()) {
    return result->error_value();
  }
  return ZX_OK;
}

class AsyncSerialClient {
 public:
  struct PendingRead {
    libsync::Completion done;
    zx::result<std::vector<uint8_t>> result = zx::error(ZX_ERR_INTERNAL);
  };

  struct PendingWrite {
    libsync::Completion done;
    zx_status_t status = ZX_ERR_INTERNAL;
  };

  struct PendingCancel {
    libsync::Completion done;
    zx_status_t status = ZX_ERR_INTERNAL;
  };

  AsyncSerialClient(fdf_dispatcher_t* dispatcher,
                    fdf::ClientEnd<fuchsia_hardware_serialimpl::Device> client_end)
      : client_(fdf_dispatcher_get_async_dispatcher(dispatcher), std::in_place) {
    client_.SyncCall([&](fdf::WireClient<fuchsia_hardware_serialimpl::Device>* client) {
      client->Bind(std::move(client_end), dispatcher);
    });
  }

  ~AsyncSerialClient() {
    client_.SyncCall(
        [](fdf::WireClient<fuchsia_hardware_serialimpl::Device>* client) { *client = {}; });
  }

  // Sends Read() followed by a same-channel GetInfo() barrier and waits for GetInfo() to reply.
  // Because messages on an fdf::Channel are dispatched in FIFO order on FtdiDevice's synchronized
  // dispatcher, FtdiDevice::Read() has definitely registered read_completer_ before this returns.
  void StartReadAndSync(PendingRead& pending, std::vector<std::string>* order = nullptr,
                        std::string tag = "") {
    libsync::Completion barrier_done;
    client_.SyncCall([&](fdf::WireClient<fuchsia_hardware_serialimpl::Device>* client) {
      fdf::Arena read_arena('READ');
      client->buffer(read_arena)
          ->Read()
          .Then([&pending, order, tag = std::move(tag)](
                    fdf::WireUnownedResult<fuchsia_hardware_serialimpl::Device::Read>& res) {
            if (!res.ok()) {
              pending.result = zx::error(res.status());
            } else if (res->is_error()) {
              pending.result = zx::error(res->error_value());
            } else {
              const auto data = res->value()->data.get();
              pending.result = zx::ok(std::vector<uint8_t>(data.begin(), data.end()));
            }
            if (order != nullptr) {
              order->push_back(tag);
            }
            pending.done.Signal();
          });

      fdf::Arena barrier_arena('BARR');
      client->buffer(barrier_arena)
          ->GetInfo()
          .Then([&barrier_done](
                    fdf::WireUnownedResult<fuchsia_hardware_serialimpl::Device::GetInfo>& res) {
            EXPECT_OK(res.status());
            barrier_done.Signal();
          });
    });
    barrier_done.Wait();
  }

  // Sends Write() asynchronously. Caller must keep |data| alive until |pending.done| is signaled.
  void StartWrite(cpp20::span<uint8_t> data, PendingWrite& pending,
                  std::vector<std::string>* order = nullptr, std::string tag = "") {
    client_.SyncCall([&](fdf::WireClient<fuchsia_hardware_serialimpl::Device>* client) {
      fdf::Arena write_arena('WRIT');
      client->buffer(write_arena)
          ->Write(fidl::VectorView<uint8_t>::FromExternal(data.data(), data.size()))
          .Then([&pending, order, tag = std::move(tag)](
                    fdf::WireUnownedResult<fuchsia_hardware_serialimpl::Device::Write>& res) {
            if (!res.ok()) {
              pending.status = res.status();
            } else if (res->is_error()) {
              pending.status = res->error_value();
            } else {
              pending.status = ZX_OK;
            }
            if (order != nullptr) {
              order->push_back(tag);
            }
            pending.done.Signal();
          });
    });
  }

  // Sends CancelAll() followed by a same-channel GetInfo() barrier so FtdiDevice::CancelAll() has
  // definitely run (registering any deferred cancel completer) before this returns.
  void StartCancelAllAndSync(PendingCancel& pending, std::vector<std::string>* order = nullptr,
                             std::string tag = "") {
    libsync::Completion barrier_done;
    client_.SyncCall([&](fdf::WireClient<fuchsia_hardware_serialimpl::Device>* client) {
      fdf::Arena cancel_arena('CNCL');
      client->buffer(cancel_arena)
          ->CancelAll()
          .Then([&pending, order, tag = std::move(tag)](
                    fdf::WireUnownedResult<fuchsia_hardware_serialimpl::Device::CancelAll>& res) {
            pending.status = res.status();
            if (order != nullptr) {
              order->push_back(tag);
            }
            pending.done.Signal();
          });

      fdf::Arena barrier_arena('BARR');
      client->buffer(barrier_arena)
          ->GetInfo()
          .Then([&barrier_done](
                    fdf::WireUnownedResult<fuchsia_hardware_serialimpl::Device::GetInfo>& res) {
            EXPECT_OK(res.status());
            barrier_done.Signal();
          });
    });
    barrier_done.Wait();
  }

  void SyncBarrierGetInfo() {
    libsync::Completion barrier_done;
    client_.SyncCall([&](fdf::WireClient<fuchsia_hardware_serialimpl::Device>* client) {
      fdf::Arena barrier_arena('BARR');
      client->buffer(barrier_arena)
          ->GetInfo()
          .Then([&barrier_done](
                    fdf::WireUnownedResult<fuchsia_hardware_serialimpl::Device::GetInfo>& res) {
            EXPECT_OK(res.status());
            barrier_done.Signal();
          });
    });
    barrier_done.Wait();
  }

 private:
  async_patterns::TestDispatcherBound<fdf::WireClient<fuchsia_hardware_serialimpl::Device>> client_;
};

class FtdiDeviceTest : public ::testing::Test {
 protected:
  struct CompleteTracker {
    std::mutex mutex;
    std::condition_variable cv;
    size_t count = 0;

    void Notify() {
      {
        std::scoped_lock lock(mutex);
        ++count;
      }
      cv.notify_all();
    }

    size_t Count() {
      std::scoped_lock lock(mutex);
      return count;
    }

    void WaitForCount(size_t target) {
      std::unique_lock lock(mutex);
      cv.wait(lock, [&] { return count >= target; });
    }
  };

  void SetUp() override {
    client_dispatcher_ = driver_test_.runtime().StartBackgroundDispatcher();
    usb_state_ = driver_test_.RunInEnvironmentTypeContext<std::shared_ptr<FakeUsbState>>(
        [](FtdiTestEnvironment& env) { return env.fake_usb().state(); });
    ASSERT_OK(driver_test_.StartDriver().status_value());
    driver_started_ = true;
    read_complete_tracker_ = std::make_shared<CompleteTracker>();
    write_complete_tracker_ = std::make_shared<CompleteTracker>();
    driver_test_.RunInDriverContext([&](FtdiDevice& dev) {
      dev.SetOnReadCompleteForTesting([t = read_complete_tracker_]() { t->Notify(); });
      dev.SetOnWriteCompleteForTesting([t = write_complete_tracker_]() { t->Notify(); });
    });
    bulk_in_ = GetFakeEndpoint(driver_test_, kBulkInAddr);
    bulk_out_ = GetFakeEndpoint(driver_test_, kBulkOutAddr);
    bulk_in_->WaitForPendingRequests(kReadReqCount);

    client_ = ConnectSerialClient();
  }

  void TearDown() override {
    AssertZeroBanjoDataPathCalls(*usb_state_);
    client_ = {};
    if (driver_started_) {
      ASSERT_OK(StopDriver().status_value());
    }
  }

  fdf::WireSyncClient<fuchsia_hardware_serialimpl::Device> ConnectSerialClient() {
    zx::result client = driver_test_.Connect<fuchsia_hardware_serialimpl::Service::Device>(
        FtdiDevice::kSerialChildName);
    ZX_ASSERT_MSG(client.is_ok(), "Failed to connect to serialimpl: %s", client.status_string());
    return fdf::WireSyncClient<fuchsia_hardware_serialimpl::Device>(*std::move(client));
  }

  AsyncSerialClient ConnectAsyncSerialClient() {
    zx::result client = driver_test_.Connect<fuchsia_hardware_serialimpl::Service::Device>(
        FtdiDevice::kSerialChildName);
    ZX_ASSERT_MSG(client.is_ok(), "Failed to connect to serialimpl: %s", client.status_string());
    return AsyncSerialClient(client_dispatcher_->get(), *std::move(client));
  }

  void CompleteRequest(uint8_t ep_addr, zx_status_t status, size_t actual) {
    driver_test_.RunInEnvironmentTypeContext([&](FtdiTestEnvironment& env) {
      env.usb_fidl().fake_endpoint(ep_addr).RequestComplete(status, actual);
    });
  }

  void CompleteRequest(uint8_t ep_addr, zx_status_t status, std::vector<uint8_t> data) {
    driver_test_.RunInEnvironmentTypeContext([&](FtdiTestEnvironment& env) {
      env.usb_fidl().fake_endpoint(ep_addr).RequestComplete(status, std::move(data));
    });
  }

  void CompleteBulkInWithPayload(cpp20::span<const uint8_t> payload, zx_status_t status = ZX_OK) {
    CompleteRequest(kBulkInAddr, status, MakeFtdiPacket(payload));
  }

  void CompleteBatch(uint8_t ep_addr, std::vector<BatchCompletionSpec> specs) {
    driver_test_.RunInEnvironmentTypeContext([&](FtdiTestEnvironment& env) {
      env.usb_fidl().fake_endpoint(ep_addr).CompleteBatch(std::move(specs));
    });
  }

  // Issues a full-pool write to prove all kWriteReqCount bulk OUT requests are available and clean.
  void VerifyFullWritePoolHealthy() {
    std::vector<uint8_t> payload = MakePattern(kWriteReqCount * kUsbBufSize, 0x33, 5);
    const size_t total_before = bulk_out_->TotalQueuedCount();

    AsyncSerialClient::PendingWrite write;
    auto async_client = ConnectAsyncSerialClient();
    async_client.StartWrite(payload, write);

    bulk_out_->WaitForTotalQueued(total_before + kWriteReqCount);
    EXPECT_EQ(bulk_out_->pending_request_count(), kWriteReqCount);

    std::vector<uint8_t> sent_data;
    sent_data.reserve(payload.size());
    std::vector<BatchCompletionSpec> specs;
    specs.reserve(kWriteReqCount);
    for (size_t i = 0; i < kWriteReqCount; ++i) {
      zx::result<uint64_t> offset = bulk_out_->PendingRequestOffsetAt(i);
      ASSERT_OK(offset.status_value());
      EXPECT_EQ(*offset, 0u);

      zx::result<std::vector<uint8_t>> chunk = bulk_out_->ReadPendingRequestDataAt(i);
      ASSERT_OK(chunk.status_value());
      EXPECT_EQ(chunk->size(), kUsbBufSize);
      sent_data.insert(sent_data.end(), chunk->begin(), chunk->end());
      specs.push_back(BatchCompletionSpec{.status = ZX_OK, .actual_or_data = chunk->size()});
    }
    EXPECT_EQ(sent_data, payload);

    CompleteBatch(kBulkOutAddr, std::move(specs));
    write.done.Wait();
    EXPECT_OK(write.status);
    EXPECT_EQ(bulk_out_->pending_request_count(), 0u);
  }

  zx::result<> StopDriver() {
    if (driver_started_) {
      driver_test_.RunInDriverContext([](FtdiDevice& dev) {
        dev.SetOnReadCompleteForTesting({});
        dev.SetOnWriteCompleteForTesting({});
      });
    }
    driver_started_ = false;
    return driver_test_.StopDriver();
  }

  size_t ReadCompleteCount() const { return read_complete_tracker_->Count(); }
  void WaitForReadCompleteCount(size_t target) { read_complete_tracker_->WaitForCount(target); }
  size_t WriteCompleteCount() const { return write_complete_tracker_->Count(); }
  void WaitForWriteCompleteCount(size_t target) { write_complete_tracker_->WaitForCount(target); }

  fdf_testing::BackgroundDriverTest<FixtureConfig>& driver_test() { return driver_test_; }
  FakeUsbState& usb_state() { return *usb_state_; }
  CustomFakeEndpoint* bulk_in() { return bulk_in_; }
  CustomFakeEndpoint* bulk_out() { return bulk_out_; }
  fdf::WireSyncClient<fuchsia_hardware_serialimpl::Device>& client() { return client_; }

 private:
  fdf_testing::BackgroundDriverTest<FixtureConfig> driver_test_;
  fdf::UnownedSynchronizedDispatcher client_dispatcher_;
  std::shared_ptr<FakeUsbState> usb_state_;
  std::shared_ptr<CompleteTracker> read_complete_tracker_;
  std::shared_ptr<CompleteTracker> write_complete_tracker_;
  CustomFakeEndpoint* bulk_in_ = nullptr;
  CustomFakeEndpoint* bulk_out_ = nullptr;
  fdf::WireSyncClient<fuchsia_hardware_serialimpl::Device> client_;
  bool driver_started_ = false;
};

TEST_F(FtdiDeviceTest, Lifetime) {
  EXPECT_EQ(bulk_in()->ConnectCount(), 1u);
  EXPECT_EQ(bulk_out()->ConnectCount(), 1u);
  EXPECT_EQ(bulk_in()->RegisteredVmoCount(), kReadReqCount);
  EXPECT_EQ(bulk_out()->RegisteredVmoCount(), kWriteReqCount);
  EXPECT_EQ(bulk_in()->pending_request_count(), kReadReqCount);
  EXPECT_EQ(bulk_in()->TotalQueuedCount(), kReadReqCount);
  EXPECT_EQ(bulk_out()->pending_request_count(), 0u);
  EXPECT_EQ(bulk_out()->TotalQueuedCount(), 0u);

  for (size_t i = 0; i < kReadReqCount; ++i) {
    zx::result<uint64_t> offset = bulk_in()->PendingRequestOffsetAt(i);
    ASSERT_OK(offset.status_value());
    EXPECT_EQ(*offset, 0u);

    zx::result<size_t> size = bulk_in()->PendingRequestBufferSizeAt(i);
    ASSERT_OK(size.status_value());
    EXPECT_EQ(*size, kUsbBufSize);
  }

  bool has_serial_child = driver_test().RunInNodeContext<bool>([](fdf_testing::TestNode& node) {
    return node.children().contains(FtdiDevice::kSerialChildName);
  });
  EXPECT_TRUE(has_serial_child);

  client() = {};
  ASSERT_OK(StopDriver().status_value());

  EXPECT_EQ(bulk_in()->CancelAllCount(), 1u);
  EXPECT_EQ(bulk_out()->CancelAllCount(), 1u);
  EXPECT_EQ(bulk_in()->pending_request_count(), 0u);
  EXPECT_EQ(bulk_out()->pending_request_count(), 0u);
  bulk_in()->WaitForUnbind();
  bulk_out()->WaitForUnbind();
}

// Regression test for https://fxbug.dev/520618993: each bulk OUT request must describe only the
// bytes copied into its buffer, not the whole remaining write.
TEST_F(FtdiDeviceTest, RequestLengthIsBytesCopied) {
  std::vector<uint8_t> write_data = MakePattern(kWriteSize);

  AsyncSerialClient::PendingWrite write;
  auto async_client = ConnectAsyncSerialClient();
  async_client.StartWrite(write_data, write);

  bulk_out()->WaitForPendingRequests(kExpectedWriteRequests);
  EXPECT_EQ(bulk_out()->pending_request_count(), kExpectedWriteRequests);

  std::vector<uint8_t> sent_data;
  std::vector<BatchCompletionSpec> specs;
  specs.reserve(kExpectedWriteRequests);
  for (size_t i = 0; i < kExpectedWriteRequests; ++i) {
    const size_t expected_length =
        std::min<size_t>(write_data.size() - sent_data.size(), kUsbBufSize);
    zx::result<uint64_t> offset = bulk_out()->PendingRequestOffsetAt(i);
    ASSERT_OK(offset.status_value());
    EXPECT_EQ(*offset, 0u);

    zx::result<size_t> buf_size = bulk_out()->PendingRequestBufferSizeAt(i);
    ASSERT_OK(buf_size.status_value());
    EXPECT_LE(*buf_size, kUsbBufSize);
    EXPECT_EQ(*buf_size, expected_length);

    zx::result<std::vector<uint8_t>> chunk = bulk_out()->ReadPendingRequestDataAt(i);
    ASSERT_OK(chunk.status_value());
    EXPECT_EQ(chunk->size(), expected_length);
    sent_data.insert(sent_data.end(), chunk->begin(), chunk->end());
    specs.push_back(BatchCompletionSpec{.status = ZX_OK, .actual_or_data = expected_length});
  }
  EXPECT_EQ(sent_data, write_data);

  CompleteBatch(kBulkOutAddr, std::move(specs));
  write.done.Wait();
  EXPECT_OK(write.status);
  EXPECT_EQ(bulk_out()->pending_request_count(), 0u);
}

TEST_F(FtdiDeviceTest, WriteCompleteRefillsRemainingData) {
  constexpr size_t kLargeWriteSize = (kWriteReqCount + 1) * kUsbBufSize + 808;
  constexpr size_t kExpectedTotalRequests = kWriteReqCount + 2;
  std::vector<uint8_t> write_data = MakePattern(kLargeWriteSize, 7, 31);

  AsyncSerialClient::PendingWrite write;
  auto async_client = ConnectAsyncSerialClient();
  async_client.StartWrite(write_data, write);

  bulk_out()->WaitForPendingRequests(kWriteReqCount);

  std::vector<uint8_t> sent_data;
  size_t total_requests = 0;
  while (total_requests < kExpectedTotalRequests) {
    bulk_out()->WaitForPendingRequests(1);
    total_requests++;

    const size_t expected_length =
        std::min<size_t>(write_data.size() - sent_data.size(), kUsbBufSize);
    zx::result<uint64_t> offset = bulk_out()->PendingRequestOffsetAt(0);
    ASSERT_OK(offset.status_value());
    EXPECT_EQ(*offset, 0u);

    zx::result<size_t> buf_size = bulk_out()->PendingRequestBufferSizeAt(0);
    ASSERT_OK(buf_size.status_value());
    EXPECT_LE(*buf_size, kUsbBufSize);
    EXPECT_EQ(*buf_size, expected_length);

    zx::result<std::vector<uint8_t>> chunk = bulk_out()->ReadPendingRequestDataAt(0);
    ASSERT_OK(chunk.status_value());
    sent_data.insert(sent_data.end(), chunk->begin(), chunk->end());

    CompleteRequest(kBulkOutAddr, ZX_OK, expected_length);
  }

  write.done.Wait();
  EXPECT_OK(write.status);
  EXPECT_EQ(sent_data, write_data);
  EXPECT_EQ(total_requests, kExpectedTotalRequests);
  EXPECT_EQ(bulk_out()->pending_request_count(), 0u);
}

TEST_F(FtdiDeviceTest, WriteErrorCancelsPendingWritesWithoutDeadlock) {
  std::vector<uint8_t> write_data(kWriteSize, 0x5A);
  zx_status_t write_status = ZX_OK;
  std::thread writer([&] { write_status = DoSyncWrite(client(), write_data); });

  bulk_out()->WaitForPendingRequests(kExpectedWriteRequests);

  // Fail the first request while the remaining requests stay queued in the fake endpoint so
  // WriteComplete() issues FIDL CancelAll() on bulk OUT and drains the rest cleanly.
  CompleteRequest(kBulkOutAddr, ZX_ERR_IO_REFUSED, size_t{0});

  writer.join();
  EXPECT_STATUS(write_status, ZX_ERR_IO_REFUSED);
  EXPECT_EQ(bulk_out()->CancelAllCount(), 1u);
  EXPECT_EQ(bulk_out()->pending_request_count(), 0u);

  // Confirm all write requests were returned to bulk_out_ep_'s free pool.
  VerifyFullWritePoolHealthy();
}

TEST_F(FtdiDeviceTest, WriteErrorWithTerminalCancelAllFailureCompletesImmediately) {
  std::vector<uint8_t> write_data = MakePattern(2 * kUsbBufSize, 0x22, 3);
  AsyncSerialClient::PendingWrite write;
  auto async_client = ConnectAsyncSerialClient();
  async_client.StartWrite(write_data, write);

  bulk_out()->WaitForPendingRequests(2);
  bulk_out()->set_cancel_all_error(ZX_ERR_IO_NOT_PRESENT, /*clear_requests=*/true);

  CompleteRequest(kBulkOutAddr, ZX_ERR_IO_REFUSED, size_t{0});
  write.done.Wait();
  EXPECT_STATUS(write.status, ZX_ERR_IO_REFUSED);
  EXPECT_EQ(bulk_out()->CancelAllCount(), 1u);
  EXPECT_EQ(bulk_out()->pending_request_count(), 0u);

  bulk_out()->set_cancel_all_error(std::nullopt);
}

TEST_F(FtdiDeviceTest, BatchedWriteCompleteMidBatchErrorAbortsRefillsWithoutLeaking) {
  // Sub-case 1: Mid-batch error after earlier completions refilled into to_queue, with remaining
  // requests still pending in bulk_out (requiring CancelAll).
  {
    SCOPED_TRACE("mid-batch error with remaining in-flight requests");
    std::vector<uint8_t> write_data = MakePattern((kWriteReqCount + 2) * kUsbBufSize, 0x11, 7);
    const size_t total_before = bulk_out()->TotalQueuedCount();
    const size_t cancels_before = bulk_out()->CancelAllCount();

    AsyncSerialClient::PendingWrite write;
    auto async_client = ConnectAsyncSerialClient();
    async_client.StartWrite(write_data, write);

    bulk_out()->WaitForTotalQueued(total_before + kWriteReqCount);
    EXPECT_EQ(bulk_out()->pending_request_count(), kWriteReqCount);

    // Batch completes req0 (OK -> would refill into to_queue) followed by req1 (error -> aborts
    // req0's refill and cancels req2 & req3).
    CompleteBatch(kBulkOutAddr,
                  {
                      BatchCompletionSpec{.status = ZX_OK, .actual_or_data = kUsbBufSize},
                      BatchCompletionSpec{.status = ZX_ERR_IO_REFUSED, .actual_or_data = size_t{0}},
                  });

    write.done.Wait();
    EXPECT_STATUS(write.status, ZX_ERR_IO_REFUSED);
    // Aborted refill must NOT have been queued on bulk_out.
    EXPECT_EQ(bulk_out()->TotalQueuedCount(), total_before + kWriteReqCount);
    EXPECT_EQ(bulk_out()->CancelAllCount(), cancels_before + 1);
    EXPECT_EQ(bulk_out()->pending_request_count(), 0u);

    VerifyFullWritePoolHealthy();
  }

  // Sub-case 2: All kWriteReqCount requests complete in one batch where the first
  // (kWriteReqCount - 1) refill into to_queue and the final request fails. All refills must be
  // aborted and Write() completes without leaking requests or issuing CancelAll.
  {
    SCOPED_TRACE("final-entry error in full batch aborts all earlier refills");
    std::vector<uint8_t> write_data = MakePattern((kWriteReqCount + 3) * kUsbBufSize, 0x41, 9);
    const size_t total_before = bulk_out()->TotalQueuedCount();
    const size_t cancels_before = bulk_out()->CancelAllCount();

    AsyncSerialClient::PendingWrite write;
    auto async_client = ConnectAsyncSerialClient();
    async_client.StartWrite(write_data, write);

    bulk_out()->WaitForTotalQueued(total_before + kWriteReqCount);
    EXPECT_EQ(bulk_out()->pending_request_count(), kWriteReqCount);

    std::vector<BatchCompletionSpec> specs;
    specs.reserve(kWriteReqCount);
    for (size_t i = 0; i + 1 < kWriteReqCount; ++i) {
      specs.push_back(BatchCompletionSpec{.status = ZX_OK, .actual_or_data = kUsbBufSize});
    }
    specs.push_back(BatchCompletionSpec{.status = ZX_ERR_IO_REFUSED, .actual_or_data = size_t{0}});
    CompleteBatch(kBulkOutAddr, std::move(specs));

    write.done.Wait();
    EXPECT_STATUS(write.status, ZX_ERR_IO_REFUSED);
    EXPECT_EQ(bulk_out()->TotalQueuedCount(), total_before + kWriteReqCount);
    EXPECT_EQ(bulk_out()->CancelAllCount(), cancels_before);
    EXPECT_EQ(bulk_out()->pending_request_count(), 0u);

    VerifyFullWritePoolHealthy();
  }
}

TEST_F(FtdiDeviceTest, StaleWriteCompletionFromAbandonedWriteDoesNotCompleteSubsequentWrite) {
  size_t expected_in_queued = kReadReqCount;

  // Sub-case 1: Abandoned Write #1's orphaned request completes with ZX_ERR_IO_REFUSED while
  // Write #2 is active. Because its vmo_id is not in Write #2's in_flight_vmo_ids, it must be
  // ignored and recycled without failing Write #2.
  {
    SCOPED_TRACE("stale error completion ignored and recycled");
    std::vector<uint8_t> write1_data = MakePattern(64, 0x11, 1);
    std::vector<uint8_t> write2_data = MakePattern(128, 0x22, 1);
    AsyncSerialClient::PendingWrite write1;
    AsyncSerialClient::PendingCancel cancel;
    AsyncSerialClient::PendingWrite write2;
    auto async_client = ConnectAsyncSerialClient();

    async_client.StartWrite(write1_data, write1);
    bulk_out()->WaitForPendingRequests(1);
    zx::result<uint64_t> vmo_id1 = bulk_out()->PendingRequestVmoIdAt(0);
    ASSERT_OK(vmo_id1.status_value());

    // Fail bulk OUT CancelAll() with terminal ZX_ERR_IO_NOT_PRESENT without completing Write #1's
    // request yet so Write #1 is abandoned while its request remains held by the endpoint server.
    bulk_out()->set_cancel_all_error(ZX_ERR_IO_NOT_PRESENT, /*clear_requests=*/false);
    async_client.StartCancelAllAndSync(cancel);
    write1.done.Wait();
    cancel.done.Wait();
    EXPECT_STATUS(write1.status, ZX_ERR_CANCELED);
    EXPECT_OK(cancel.status);
    EXPECT_EQ(bulk_out()->pending_request_count(), 1u);
    expected_in_queued += kReadReqCount;
    bulk_in()->WaitForTotalQueued(expected_in_queued);

    // Restore bulk OUT CancelAll() and start Write #2, which pops a distinct vmo_id.
    bulk_out()->set_cancel_all_error(std::nullopt);
    async_client.StartWrite(write2_data, write2);
    bulk_out()->WaitForPendingRequests(2);
    zx::result<uint64_t> vmo_id2 = bulk_out()->PendingRequestVmoIdAt(1);
    ASSERT_OK(vmo_id2.status_value());
    EXPECT_NE(*vmo_id1, *vmo_id2);

    // Complete Write #1's orphaned request with an error followed on the same FIFO channel by
    // Write #2's actual request with ZX_OK: Write #2 must succeed with ZX_OK.
    CompleteBatch(kBulkOutAddr,
                  {
                      BatchCompletionSpec{.status = ZX_ERR_IO_REFUSED, .actual_or_data = size_t{0}},
                      BatchCompletionSpec{.status = ZX_OK, .actual_or_data = write2_data.size()},
                  });
    write2.done.Wait();
    EXPECT_OK(write2.status);
    EXPECT_EQ(bulk_out()->pending_request_count(), 0u);

    // Verify Write #1's orphaned request was recycled into the pool (all kWriteReqCount requests
    // can be queued simultaneously).
    VerifyFullWritePoolHealthy();
  }

  // Sub-case 2: Abandoned Write #1's orphaned request completes with ZX_OK while a multi-request
  // Write #2 (with remaining data to refill) is active. Write #1's stale completion must be
  // ignored and recycled rather than refilling or prematurely completing Write #2.
  {
    SCOPED_TRACE("stale ZX_OK completion does not refill or prematurely complete Write #2");
    std::vector<uint8_t> write1_data = MakePattern(64, 0x33, 1);
    std::vector<uint8_t> write2_data = MakePattern(kWriteReqCount * kUsbBufSize, 0x44, 3);
    AsyncSerialClient::PendingWrite write1;
    AsyncSerialClient::PendingCancel cancel;
    AsyncSerialClient::PendingWrite write2;
    auto async_client = ConnectAsyncSerialClient();

    async_client.StartWrite(write1_data, write1);
    bulk_out()->WaitForPendingRequests(1);
    zx::result<uint64_t> vmo_id1 = bulk_out()->PendingRequestVmoIdAt(0);
    ASSERT_OK(vmo_id1.status_value());

    bulk_out()->set_cancel_all_error(ZX_ERR_IO_NOT_PRESENT, /*clear_requests=*/false);
    async_client.StartCancelAllAndSync(cancel);
    write1.done.Wait();
    cancel.done.Wait();
    EXPECT_STATUS(write1.status, ZX_ERR_CANCELED);
    EXPECT_OK(cancel.status);
    EXPECT_EQ(bulk_out()->pending_request_count(), 1u);
    expected_in_queued += kReadReqCount;
    bulk_in()->WaitForTotalQueued(expected_in_queued);

    // Restore bulk OUT CancelAll() and start Write #2: with 1 request orphaned, Write #2 queues
    // the remaining (kWriteReqCount - 1) requests and leaves 1 chunk in write_context_->data.
    bulk_out()->set_cancel_all_error(std::nullopt);
    const size_t total_before_write2 = bulk_out()->TotalQueuedCount();
    async_client.StartWrite(write2_data, write2);
    bulk_out()->WaitForTotalQueued(total_before_write2 + (kWriteReqCount - 1));
    EXPECT_EQ(bulk_out()->pending_request_count(), kWriteReqCount);

    zx::result<uint64_t> vmo_id2_first = bulk_out()->PendingRequestVmoIdAt(1);
    ASSERT_OK(vmo_id2_first.status_value());
    EXPECT_NE(*vmo_id1, *vmo_id2_first);

    // Complete Write #1's orphaned request (index 0) and Write #2's first request (index 1) with
    // ZX_OK in FIFO order. Waiting for the single refill request on bulk_out is a deterministic
    // FIFO causal barrier proving Write #1's completion was processed before checking write2.done.
    const size_t total_before_refill = bulk_out()->TotalQueuedCount();
    CompleteBatch(kBulkOutAddr,
                  {
                      BatchCompletionSpec{.status = ZX_OK, .actual_or_data = write1_data.size()},
                      BatchCompletionSpec{.status = ZX_OK, .actual_or_data = kUsbBufSize},
                  });
    bulk_out()->WaitForTotalQueued(total_before_refill + 1);
    EXPECT_EQ(bulk_out()->pending_request_count(), kWriteReqCount - 1);

    // The refill must reuse Write #2's own vmo_id (not abandoned Write #1's vmo_id) and carry the
    // final chunk of write2_data.
    const size_t refilled_idx = kWriteReqCount - 2;
    zx::result<uint64_t> refilled_vmo_id = bulk_out()->PendingRequestVmoIdAt(refilled_idx);
    ASSERT_OK(refilled_vmo_id.status_value());
    EXPECT_EQ(*refilled_vmo_id, *vmo_id2_first);

    zx::result<std::vector<uint8_t>> refilled_chunk =
        bulk_out()->ReadPendingRequestDataAt(refilled_idx);
    ASSERT_OK(refilled_chunk.status_value());
    const auto final_chunk_offset = static_cast<std::ptrdiff_t>((kWriteReqCount - 1) * kUsbBufSize);
    EXPECT_EQ(*refilled_chunk,
              std::vector<uint8_t>(write2_data.begin() + final_chunk_offset, write2_data.end()));

    async_client.SyncBarrierGetInfo();
    EXPECT_FALSE(write2.done.signaled());

    // Complete Write #2's remaining requests and verify Write #2 completes with ZX_OK.
    std::vector<BatchCompletionSpec> remaining_specs(
        kWriteReqCount - 1, BatchCompletionSpec{.status = ZX_OK, .actual_or_data = kUsbBufSize});
    CompleteBatch(kBulkOutAddr, std::move(remaining_specs));
    write2.done.Wait();
    EXPECT_OK(write2.status);
    EXPECT_EQ(bulk_out()->pending_request_count(), 0u);

    // Verify Write #1's orphaned request was recycled back into the pool.
    VerifyFullWritePoolHealthy();
  }
}

TEST_F(FtdiDeviceTest, ReadAndWriteRoundTrip) {
  // Declare pending states before |async_client| so ~AsyncSerialClient unbinds before they are
  // destroyed if an assertion fails mid-test.
  AsyncSerialClient::PendingRead pending;
  AsyncSerialClient::PendingWrite write;
  auto async_client = ConnectAsyncSerialClient();

  // Deferred Read() completed with a valid packet containing 2 FTDI status bytes + payload.
  async_client.StartReadAndSync(pending);

  const std::vector<uint8_t> expected_read = {'h', 'e', 'l', 'l', 'o'};
  CompleteBulkInWithPayload(expected_read);

  pending.done.Wait();
  ASSERT_OK(pending.result.status_value());
  EXPECT_EQ(*pending.result, expected_read);
  bulk_in()->WaitForTotalQueued(kReadReqCount + 1);
  EXPECT_EQ(bulk_in()->pending_request_count(), kReadReqCount);

  // Write() round trip.
  std::vector<uint8_t> write_data = {'p', 'i', 'n', 'g'};
  async_client.StartWrite(write_data, write);

  bulk_out()->WaitForPendingRequests(1);
  zx::result<std::vector<uint8_t>> observed_write = bulk_out()->ReadPendingRequestDataAt(0);
  ASSERT_OK(observed_write.status_value());
  EXPECT_EQ(*observed_write, write_data);

  CompleteRequest(kBulkOutAddr, ZX_OK, write_data.size());
  write.done.Wait();
  EXPECT_OK(write.status);
  EXPECT_EQ(bulk_out()->pending_request_count(), 0u);
}

TEST_F(FtdiDeviceTest, BatchedReadCompleteDeliversFirstAndBuffersSecond) {
  AsyncSerialClient::PendingRead parked_read;
  auto async_client = ConnectAsyncSerialClient();
  async_client.StartReadAndSync(parked_read);

  const std::vector<uint8_t> first_payload = {'f', 'i', 'r', 's', 't'};
  const std::vector<uint8_t> second_payload = {'s', 'e', 'c', 'o', 'n', 'd'};

  // Deliver two FTDI packets in a single OnCompletion batch.
  CompleteBatch(
      kBulkInAddr,
      {
          BatchCompletionSpec{.status = ZX_OK, .actual_or_data = MakeFtdiPacket(first_payload)},
          BatchCompletionSpec{.status = ZX_OK, .actual_or_data = MakeFtdiPacket(second_payload)},
      });

  // First packet wakes the parked Read() and re-queues immediately; second packet stays buffered
  // in completed_reads_queue_ with its 2-byte FTDI status header stripped.
  parked_read.done.Wait();
  ASSERT_OK(parked_read.result.status_value());
  EXPECT_EQ(*parked_read.result, first_payload);
  bulk_in()->WaitForTotalQueued(kReadReqCount + 1);
  EXPECT_EQ(bulk_in()->TotalQueuedCount(), kReadReqCount + 1);
  EXPECT_EQ(bulk_in()->pending_request_count(), kReadReqCount - 1);

  // Follow-up Read() immediately returns the buffered second packet and re-queues its request.
  zx::result<std::vector<uint8_t>> second_read = DoSyncRead(client());
  ASSERT_OK(second_read.status_value());
  EXPECT_EQ(*second_read, second_payload);
  bulk_in()->WaitForTotalQueued(kReadReqCount + 2);
  EXPECT_EQ(bulk_in()->pending_request_count(), kReadReqCount);
}

TEST_F(FtdiDeviceTest, BufferedReadPartialAndRequeue) {
  constexpr size_t kMaxPayloadPerPacket = kUsbBufSize - kFtdiStatusSize;
  constexpr size_t kPacketCount = 5;
  constexpr size_t kTotalPayload = kPacketCount * kMaxPayloadPerPacket;
  static_assert(kTotalPayload > fuchsia_io::wire::kMaxBuf);
  static_assert(kPacketCount + 1 <= kReadReqCount);

  // Park a probe Read() and deliver [probe_pkt, pkt0..pkt4] in one OnCompletion batch. When
  // probe_read completes, ReadComplete() has deterministically buffered all 5 payload packets in
  // completed_reads_queue_ and re-queued only the probe request.
  AsyncSerialClient::PendingRead probe_read;
  auto async_client = ConnectAsyncSerialClient();
  async_client.StartReadAndSync(probe_read);

  const std::vector<uint8_t> probe_payload = {0xAA};
  std::vector<BatchCompletionSpec> batch;
  batch.reserve(kPacketCount + 1);
  batch.push_back(
      BatchCompletionSpec{.status = ZX_OK, .actual_or_data = MakeFtdiPacket(probe_payload)});

  std::vector<uint8_t> expected_payload;
  expected_payload.reserve(kTotalPayload);
  for (size_t pkt = 0; pkt < kPacketCount; ++pkt) {
    std::vector<uint8_t> chunk(kMaxPayloadPerPacket);
    for (size_t i = 0; i < chunk.size(); ++i) {
      chunk[i] = static_cast<uint8_t>(((pkt * 53u) + i) & 0xFFu);
    }
    expected_payload.insert(expected_payload.end(), chunk.begin(), chunk.end());
    batch.push_back(BatchCompletionSpec{.status = ZX_OK, .actual_or_data = MakeFtdiPacket(chunk)});
  }

  CompleteBatch(kBulkInAddr, std::move(batch));
  probe_read.done.Wait();
  ASSERT_OK(probe_read.result.status_value());
  EXPECT_EQ(*probe_read.result, probe_payload);
  bulk_in()->WaitForTotalQueued(kReadReqCount + 1);
  EXPECT_EQ(bulk_in()->pending_request_count(), kReadReqCount - kPacketCount);

  // First Read() consumes fuchsia_io::wire::kMaxBuf bytes (4 full packets + partial 5th packet).
  // Only the 4 fully consumed packets must be re-queued.
  zx::result<std::vector<uint8_t>> first_read = DoSyncRead(client());
  ASSERT_OK(first_read.status_value());
  ASSERT_EQ(first_read->size(), fuchsia_io::wire::kMaxBuf);
  EXPECT_TRUE(std::equal(first_read->begin(), first_read->end(), expected_payload.begin()));
  bulk_in()->WaitForTotalQueued(kReadReqCount + 5);
  EXPECT_EQ(bulk_in()->pending_request_count(), kReadReqCount - 1);

  // Second Read() consumes the remaining bytes of the 5th packet and re-queues it.
  zx::result<std::vector<uint8_t>> second_read = DoSyncRead(client());
  ASSERT_OK(second_read.status_value());
  ASSERT_EQ(second_read->size(), kTotalPayload - fuchsia_io::wire::kMaxBuf);
  EXPECT_TRUE(std::equal(second_read->begin(), second_read->end(),
                         expected_payload.begin() + fuchsia_io::wire::kMaxBuf));
  bulk_in()->WaitForTotalQueued(kReadReqCount + 6);
  EXPECT_EQ(bulk_in()->pending_request_count(), kReadReqCount);
}

TEST_F(FtdiDeviceTest, AlreadyBoundConcurrentReadAndWrite) {
  AsyncSerialClient::PendingRead first_read;
  auto async_read_client = ConnectAsyncSerialClient();
  auto client2 = ConnectSerialClient();

  // Concurrent Read().
  async_read_client.StartReadAndSync(first_read);

  zx::result<std::vector<uint8_t>> second_read = DoSyncRead(client2);
  EXPECT_STATUS(second_read.status_value(), ZX_ERR_ALREADY_BOUND);

  const std::vector<uint8_t> payload = {0x42};
  CompleteBulkInWithPayload(payload);
  first_read.done.Wait();
  ASSERT_OK(first_read.result.status_value());
  EXPECT_EQ(*first_read.result, payload);
  bulk_in()->WaitForTotalQueued(kReadReqCount + 1);

  // Concurrent Write().
  std::vector<uint8_t> write_data = {0x11, 0x22, 0x33};
  zx_status_t first_write = ZX_ERR_INTERNAL;
  std::thread writer([&] { first_write = DoSyncWrite(client(), write_data); });
  bulk_out()->WaitForPendingRequests(1);

  EXPECT_STATUS(DoSyncWrite(client2, write_data), ZX_ERR_ALREADY_BOUND);

  CompleteRequest(kBulkOutAddr, ZX_OK, write_data.size());
  writer.join();
  EXPECT_OK(first_write);
}

TEST_F(FtdiDeviceTest, GetInfoAndConfigBaudrate) {
  {
    fdf::Arena arena('TEST');
    auto info = client().buffer(arena)->GetInfo();
    ASSERT_OK(info.status());
    ASSERT_TRUE(info->is_ok());
    EXPECT_EQ(info->value()->info.serial_class, fuchsia_hardware_serial::Class::kGeneric);
  }

  // Verify Start() sent Reset and SetBaudrate(115200).
  std::vector<FakeUsbState::ControlOutCall> init_calls = usb_state().TakeControlOutCalls();
  ASSERT_EQ(init_calls.size(), 2u);
  EXPECT_EQ(init_calls[0].request, kFtdiSioResetRequest);
  EXPECT_EQ(init_calls[1].request, kFtdiSioSetBaudrate);

  // Configure to an exact achievable baud rate (9600: 48000000 / 5000 == 9600).
  EXPECT_OK(DoSyncConfig(client(), 9600));
  std::vector<FakeUsbState::ControlOutCall> calls = usb_state().TakeControlOutCalls();
  ASSERT_EQ(calls.size(), 1u);
  EXPECT_EQ(calls[0].request, kFtdiSioSetBaudrate);

  // Repeating the same baud rate must skip redundant ControlOut calls.
  EXPECT_OK(DoSyncConfig(client(), 9600));
  EXPECT_TRUE(usb_state().TakeControlOutCalls().empty());

  // Failed ControlOut propagates error and leaves cached baudrate unchanged.
  usb_state().SetControlOutStatus(kFtdiSioSetBaudrate, ZX_ERR_IO);
  EXPECT_STATUS(DoSyncConfig(client(), 19200), ZX_ERR_IO);
  EXPECT_EQ(usb_state().TakeControlOutCalls().size(), 1u);

  usb_state().SetControlOutStatus(kFtdiSioSetBaudrate, ZX_OK);
  EXPECT_OK(DoSyncConfig(client(), 9600));
  EXPECT_TRUE(usb_state().TakeControlOutCalls().empty());

  // Zero baud rate must be rejected without dividing by zero or issuing ControlOut.
  {
    fdf::Arena arena('TEST');
    auto cfg = client().buffer(arena)->Config(0, 0);
    ASSERT_OK(cfg.status());
    ASSERT_TRUE(cfg->is_error());
    EXPECT_EQ(cfg->error_value(), ZX_ERR_INVALID_ARGS);
  }
  EXPECT_TRUE(usb_state().TakeControlOutCalls().empty());
}

TEST_F(FtdiDeviceTest, CancelAllAbortsPendingReadAndWrite) {
  AsyncSerialClient::PendingRead pending_read;
  AsyncSerialClient::PendingRead pending_read2;
  AsyncSerialClient::PendingCancel cancel1;
  AsyncSerialClient::PendingCancel cancel2;
  auto async_read_client = ConnectAsyncSerialClient();
  auto async_cancel_client1 = ConnectAsyncSerialClient();
  auto async_cancel_client2 = ConnectAsyncSerialClient();

  // Defer bulk-OUT cancel completions so both concurrent CancelAll calls stay pending until the
  // in-flight write drains.
  bulk_out()->set_defer_cancel_completions(true);

  async_read_client.StartReadAndSync(pending_read);

  std::vector<uint8_t> write_data(64, 0x33);
  zx_status_t write_status = ZX_OK;
  std::thread writer([&] { write_status = DoSyncWrite(client(), write_data); });
  bulk_out()->WaitForPendingRequests(1);

  async_cancel_client1.StartCancelAllAndSync(cancel1);
  bulk_out()->WaitForCancelAll(1);

  // Pending Read() is aborted immediately during the first CancelAll().
  pending_read.done.Wait();
  EXPECT_STATUS(pending_read.result.status_value(), ZX_ERR_CANCELED);
  EXPECT_FALSE(cancel1.done.signaled());

  // A second concurrent CancelAll() is also deferred until the pending write drains without
  // issuing a duplicate bulk-OUT CancelAll().
  async_cancel_client2.StartCancelAllAndSync(cancel2);
  EXPECT_FALSE(cancel1.done.signaled());
  EXPECT_FALSE(cancel2.done.signaled());
  EXPECT_EQ(bulk_out()->CancelAllCount(), 1u);

  // Completing the deferred bulk-OUT request finishes Write() and both CancelAll() calls.
  EXPECT_EQ(bulk_out()->DeferredCancelCompletionCount(), 1u);
  driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment& env) {
    env.usb_fidl().fake_endpoint(kBulkOutAddr).FlushDeferredCancelCompletions();
  });

  writer.join();
  cancel1.done.Wait();
  cancel2.done.Wait();
  EXPECT_STATUS(write_status, ZX_ERR_CANCELED);
  EXPECT_OK(cancel1.status);
  EXPECT_OK(cancel2.status);

  // Wait for bulk-IN CancelAll re-arms to finish before starting the second CancelAll sub-case.
  bulk_in()->WaitForTotalQueued(2 * kReadReqCount);
  bulk_in()->WaitForPendingRequests(kReadReqCount);

  // Restore synchronous cancel and verify CancelAll() with only a pending Read() replies cleanly.
  bulk_out()->set_defer_cancel_completions(false);
  async_read_client.StartReadAndSync(pending_read2);

  {
    fdf::Arena arena('TEST');
    EXPECT_OK(client().buffer(arena)->CancelAll().status());
  }
  pending_read2.done.Wait();
  EXPECT_STATUS(pending_read2.result.status_value(), ZX_ERR_CANCELED);
  bulk_in()->WaitForTotalQueued(3 * kReadReqCount);
  EXPECT_EQ(bulk_in()->pending_request_count(), kReadReqCount);
  EXPECT_EQ(bulk_out()->pending_request_count(), 0u);
  VerifyFullWritePoolHealthy();
}

TEST_F(FtdiDeviceTest, CancelAllWithTerminalEndpointErrorCompletesWriteAndResetsRearms) {
  std::vector<uint8_t> write_data = MakePattern(2 * kUsbBufSize, 0x45, 3);
  std::vector<std::string> completion_order;
  AsyncSerialClient::PendingWrite write;
  AsyncSerialClient::PendingCancel cancel;
  AsyncSerialClient::PendingRead read1;
  AsyncSerialClient::PendingRead read2;
  auto async_client = ConnectAsyncSerialClient();

  async_client.StartWrite(write_data, write, &completion_order, "write");
  bulk_out()->WaitForPendingRequests(2);

  // Keep bulk IN requests queued while failing CancelAll so we can later verify per-VMO
  // expect_cancel_rearm state was cleared.
  bulk_in()->set_cancel_all_error(ZX_ERR_IO_NOT_PRESENT, /*clear_requests=*/false);
  bulk_out()->set_cancel_all_error(ZX_ERR_IO_NOT_PRESENT, /*clear_requests=*/true);

  async_client.StartCancelAllAndSync(cancel, &completion_order, "cancel_all");
  write.done.Wait();
  cancel.done.Wait();
  EXPECT_STATUS(write.status, ZX_ERR_CANCELED);
  EXPECT_OK(cancel.status);
  EXPECT_EQ(completion_order, (std::vector<std::string>{"write", "cancel_all"}));
  EXPECT_EQ(bulk_in()->CancelAllCount(), 1u);
  EXPECT_EQ(bulk_out()->CancelAllCount(), 1u);
  EXPECT_EQ(bulk_out()->pending_request_count(), 0u);

  // Clear injected CancelAll errors so subsequent operations and teardown cancel cleanly.
  bulk_in()->set_cancel_all_error(std::nullopt);
  bulk_out()->set_cancel_all_error(std::nullopt);

  // Because bulk IN CancelAll failed, expect_cancel_rearm must have been cleared on all active
  // bulk-IN VMOs: a subsequent ZX_ERR_CANCELED on bulk IN must fail a parked Read() and park the
  // request rather than re-arming it.
  async_client.StartReadAndSync(read1);
  CompleteRequest(kBulkInAddr, ZX_ERR_CANCELED, size_t{0});
  read1.done.Wait();
  EXPECT_STATUS(read1.result.status_value(), ZX_ERR_CANCELED);

  // FIFO causal barrier on bulk IN confirming the canceled request was parked and not re-queued.
  async_client.StartReadAndSync(read2);
  const std::vector<uint8_t> probe = {0xAB, 0xCD};
  CompleteBulkInWithPayload(probe);
  read2.done.Wait();
  ASSERT_OK(read2.result.status_value());
  EXPECT_EQ(*read2.result, probe);
  bulk_in()->WaitForTotalQueued(kReadReqCount + 1);
  EXPECT_EQ(bulk_in()->TotalQueuedCount(), kReadReqCount + 1);
  EXPECT_EQ(bulk_in()->pending_request_count(), kReadReqCount - 1);
}

TEST_F(FtdiDeviceTest, RemoteClosedCompletesPendingRead) {
  AsyncSerialClient::PendingRead pending_read;
  AsyncSerialClient::PendingRead probe_read;
  auto async_read_client = ConnectAsyncSerialClient();
  async_read_client.StartReadAndSync(pending_read);

  CompleteRequest(kBulkInAddr, ZX_ERR_IO_NOT_PRESENT, size_t{0});
  pending_read.done.Wait();
  EXPECT_STATUS(pending_read.result.status_value(), ZX_ERR_IO_NOT_PRESENT);

  // FIFO causal barrier confirming the request was parked and not re-queued after remote closed.
  async_read_client.StartReadAndSync(probe_read);
  const std::vector<uint8_t> probe = {0x55};
  CompleteBulkInWithPayload(probe);
  probe_read.done.Wait();
  ASSERT_OK(probe_read.result.status_value());
  EXPECT_EQ(*probe_read.result, probe);

  bulk_in()->WaitForTotalQueued(kReadReqCount + 1);
  EXPECT_EQ(bulk_in()->TotalQueuedCount(), kReadReqCount + 1);
  EXPECT_EQ(bulk_in()->pending_request_count(), kReadReqCount - 1);
}

TEST_F(FtdiDeviceTest, BulkInStatusOnlyAndShortPackets) {
  AsyncSerialClient::PendingRead status_only_read;
  AsyncSerialClient::PendingRead probe_read;
  AsyncSerialClient::PendingRead zero_byte_read;
  AsyncSerialClient::PendingRead one_byte_read;
  auto async_client = ConnectAsyncSerialClient();
  size_t expected_total_queued = kReadReqCount;

  // 1. 2-byte status-only packet (transfer_size == 2) wakes a parked Read() with 0-byte payload
  //    and re-queues the bulk IN request.
  async_client.StartReadAndSync(status_only_read);
  CompleteBulkInWithPayload({});
  status_only_read.done.Wait();
  ASSERT_OK(status_only_read.result.status_value());
  EXPECT_TRUE(status_only_read.result->empty());
  expected_total_queued += 1;
  bulk_in()->WaitForTotalQueued(expected_total_queued);
  EXPECT_EQ(bulk_in()->pending_request_count(), kReadReqCount);

  // 2. Buffered 2-byte status-only packet followed by a real payload packet: Read() consumes and
  //    re-queues the 0-byte entry and returns the following payload.
  async_client.StartReadAndSync(probe_read);
  const std::vector<uint8_t> probe_payload = {0x11};
  const std::vector<uint8_t> real_payload = {'X', 'Y', 'Z'};
  CompleteBatch(
      kBulkInAddr,
      {
          BatchCompletionSpec{.status = ZX_OK, .actual_or_data = MakeFtdiPacket(probe_payload)},
          BatchCompletionSpec{.status = ZX_OK, .actual_or_data = MakeFtdiPacket({})},
          BatchCompletionSpec{.status = ZX_OK, .actual_or_data = MakeFtdiPacket(real_payload)},
      });
  probe_read.done.Wait();
  ASSERT_OK(probe_read.result.status_value());
  EXPECT_EQ(*probe_read.result, probe_payload);
  expected_total_queued += 1;
  bulk_in()->WaitForTotalQueued(expected_total_queued);

  zx::result<std::vector<uint8_t>> buffered_read = DoSyncRead(client());
  ASSERT_OK(buffered_read.status_value());
  EXPECT_EQ(*buffered_read, real_payload);
  expected_total_queued += 2;
  bulk_in()->WaitForTotalQueued(expected_total_queued);
  EXPECT_EQ(bulk_in()->pending_request_count(), kReadReqCount);

  // 3. Short bulk-IN packets (< 2 FTDI status bytes: 0 bytes and 1 byte) return ZX_ERR_IO_INVALID
  //    and re-queue.
  async_client.StartReadAndSync(zero_byte_read);
  CompleteRequest(kBulkInAddr, ZX_OK, size_t{0});
  zero_byte_read.done.Wait();
  EXPECT_STATUS(zero_byte_read.result.status_value(), ZX_ERR_IO_INVALID);
  expected_total_queued += 1;
  bulk_in()->WaitForTotalQueued(expected_total_queued);
  EXPECT_EQ(bulk_in()->pending_request_count(), kReadReqCount);

  async_client.StartReadAndSync(one_byte_read);
  CompleteRequest(kBulkInAddr, ZX_OK, std::vector<uint8_t>{0x01});
  one_byte_read.done.Wait();
  EXPECT_STATUS(one_byte_read.result.status_value(), ZX_ERR_IO_INVALID);
  expected_total_queued += 1;
  bulk_in()->WaitForTotalQueued(expected_total_queued);
  EXPECT_EQ(bulk_in()->pending_request_count(), kReadReqCount);
}

TEST_F(FtdiDeviceTest, BulkInPermanentErrorParksRequest) {
  constexpr std::array<zx_status_t, 4> kPermanentErrors = {
      ZX_ERR_INVALID_ARGS,
      ZX_ERR_NOT_SUPPORTED,
      ZX_ERR_BAD_STATE,
      ZX_ERR_INTERNAL,
  };

  size_t expected_pending = kReadReqCount;
  size_t expected_total = kReadReqCount;
  for (zx_status_t err : kPermanentErrors) {
    SCOPED_TRACE(zx_status_get_string(err));
    AsyncSerialClient::PendingRead failed_read;
    AsyncSerialClient::PendingRead probe_read;
    auto async_client = ConnectAsyncSerialClient();

    async_client.StartReadAndSync(failed_read);
    CompleteRequest(kBulkInAddr, err, size_t{0});
    failed_read.done.Wait();
    EXPECT_STATUS(failed_read.result.status_value(), err);
    expected_pending--;

    // FIFO causal barrier on bulk IN: when this valid request's re-queue arrives, any erroneous
    // re-queue from the permanent error would already have arrived.
    async_client.StartReadAndSync(probe_read);
    const std::vector<uint8_t> probe = {0xAA};
    CompleteBulkInWithPayload(probe);
    probe_read.done.Wait();
    ASSERT_OK(probe_read.result.status_value());
    EXPECT_EQ(*probe_read.result, probe);

    expected_total++;
    bulk_in()->WaitForTotalQueued(expected_total);
    EXPECT_EQ(bulk_in()->TotalQueuedCount(), expected_total);
    EXPECT_EQ(bulk_in()->pending_request_count(), expected_pending);
  }
}

TEST_F(FtdiDeviceTest, BulkInUnexpectedCancelFailsReadAndParksRequest) {
  AsyncSerialClient::PendingRead read1;
  AsyncSerialClient::PendingRead read2;
  auto async_client = ConnectAsyncSerialClient();

  async_client.StartReadAndSync(read1);

  // Without serialimpl::Device::CancelAll(), a ZX_ERR_CANCELED completion is unexpected and must
  // fail the pending Read() and park the request instead of spinning in a re-queue loop.
  CompleteRequest(kBulkInAddr, ZX_ERR_CANCELED, size_t{0});
  read1.done.Wait();
  EXPECT_STATUS(read1.result.status_value(), ZX_ERR_CANCELED);

  async_client.StartReadAndSync(read2);
  const std::vector<uint8_t> probe = {0x77};
  CompleteBulkInWithPayload(probe);
  read2.done.Wait();
  ASSERT_OK(read2.result.status_value());
  EXPECT_EQ(*read2.result, probe);

  bulk_in()->WaitForTotalQueued(kReadReqCount + 1);
  EXPECT_EQ(bulk_in()->TotalQueuedCount(), kReadReqCount + 1);
  EXPECT_EQ(bulk_in()->pending_request_count(), kReadReqCount - 1);
}

TEST_F(FtdiDeviceTest, BulkInCancelAllRearmsRequestsWithoutFailingNewRead) {
  AsyncSerialClient::PendingRead read1;
  AsyncSerialClient::PendingRead read2;
  AsyncSerialClient::PendingCancel cancel;
  auto async_client = ConnectAsyncSerialClient();

  bulk_in()->set_defer_cancel_completions(true);

  async_client.StartReadAndSync(read1);

  async_client.StartCancelAllAndSync(cancel);
  read1.done.Wait();
  cancel.done.Wait();
  EXPECT_STATUS(read1.result.status_value(), ZX_ERR_CANCELED);
  EXPECT_OK(cancel.status);
  EXPECT_EQ(bulk_in()->CancelAllCount(), 1u);
  EXPECT_EQ(bulk_out()->CancelAllCount(), 1u);
  EXPECT_EQ(bulk_in()->pending_request_count(), 0u);
  EXPECT_EQ(bulk_in()->DeferredCancelCompletionCount(), kReadReqCount);

  // Park a new Read() BEFORE the stale ZX_ERR_CANCELED completions from CancelAll() arrive.
  async_client.StartReadAndSync(read2);
  EXPECT_FALSE(read2.done.signaled());

  // Spurious untracked-vmo_id completion must not trigger resync or consume per-VMO
  // expect_cancel_rearm state before the real canceled requests arrive.
  const size_t rc_before = ReadCompleteCount();
  driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment& env) {
    env.usb_fidl()
        .fake_endpoint(kBulkInAddr)
        .SendCompletionWithVmoId(0xDEADBEEFu, ZX_ERR_CANCELED, 0);
  });
  WaitForReadCompleteCount(rc_before + 1);
  EXPECT_EQ(bulk_in()->CancelAllCount(), 1u);
  async_client.SyncBarrierGetInfo();
  EXPECT_FALSE(read2.done.signaled());

  // Flush the stale cancel completions (including a StopEndpoint head TRB completing with
  // ZX_ERR_IO_INVALID, matching real xHCI hardware): all bulk IN requests must be re-armed without
  // failing read2.
  driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment& env) {
    env.usb_fidl().fake_endpoint(kBulkInAddr).FlushDeferredCancelCompletions(1, ZX_ERR_IO_INVALID);
    env.usb_fidl().fake_endpoint(kBulkInAddr).FlushDeferredCancelCompletions();
  });
  WaitForReadCompleteCount(rc_before + 2);
  bulk_in()->WaitForTotalQueued(2 * kReadReqCount);
  bulk_in()->WaitForPendingRequests(kReadReqCount);

  async_client.SyncBarrierGetInfo();
  EXPECT_FALSE(read2.done.signaled());

  bulk_in()->set_defer_cancel_completions(false);

  const std::vector<uint8_t> fresh_data = {0xCA, 0xFE, 0xBA, 0xBE};
  CompleteBulkInWithPayload(fresh_data);
  read2.done.Wait();
  ASSERT_OK(read2.result.status_value());
  EXPECT_EQ(*read2.result, fresh_data);
  bulk_in()->WaitForTotalQueued((2 * kReadReqCount) + 1);
}

TEST_F(FtdiDeviceTest, BulkInCancelAllWithMissingRequestResyncStillRearms) {
  AsyncSerialClient::PendingRead read1;
  AsyncSerialClient::PendingRead read2;
  AsyncSerialClient::PendingCancel cancel;
  auto async_client = ConnectAsyncSerialClient();

  bulk_in()->set_defer_cancel_completions(true);

  async_client.StartReadAndSync(read1);
  async_client.StartCancelAllAndSync(cancel);
  read1.done.Wait();
  cancel.done.Wait();
  EXPECT_STATUS(read1.result.status_value(), ZX_ERR_CANCELED);
  EXPECT_OK(cancel.status);
  EXPECT_EQ(bulk_in()->DeferredCancelCompletionCount(), kReadReqCount);

  async_client.StartReadAndSync(read2);
  EXPECT_FALSE(read2.done.signaled());

  // Missing-request completion triggers resync CancelAll without failing read2 or losing the
  // deferred canceled completions once flushed.
  const size_t rc_before = ReadCompleteCount();
  driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment& env) {
    env.usb_fidl().fake_endpoint(kBulkInAddr).SendCompletionWithoutRequest(ZX_ERR_CANCELED, 0);
  });
  bulk_in()->WaitForCancelAll(2);
  WaitForReadCompleteCount(rc_before + 1);
  async_client.SyncBarrierGetInfo();
  EXPECT_FALSE(read2.done.signaled());

  driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment& env) {
    env.usb_fidl().fake_endpoint(kBulkInAddr).FlushDeferredCancelCompletions();
  });
  WaitForReadCompleteCount(rc_before + 2);
  bulk_in()->WaitForTotalQueued(2 * kReadReqCount);
  bulk_in()->WaitForPendingRequests(kReadReqCount);
  async_client.SyncBarrierGetInfo();
  EXPECT_FALSE(read2.done.signaled());

  bulk_in()->set_defer_cancel_completions(false);

  const std::vector<uint8_t> fresh_data = {0xCA, 0xFE, 0xBA, 0xBE};
  CompleteBulkInWithPayload(fresh_data);
  read2.done.Wait();
  ASSERT_OK(read2.result.status_value());
  EXPECT_EQ(*read2.result, fresh_data);
}

TEST_F(FtdiDeviceTest, BulkInDoubleCancelAllWithSecondFailureStillRearmsFirst) {
  AsyncSerialClient::PendingRead read1;
  AsyncSerialClient::PendingRead read2;
  AsyncSerialClient::PendingCancel cancel1;
  AsyncSerialClient::PendingCancel cancel2;
  auto async_client = ConnectAsyncSerialClient();

  bulk_in()->set_defer_cancel_completions(true);
  async_client.StartReadAndSync(read1);

  async_client.StartCancelAllAndSync(cancel1);
  read1.done.Wait();
  cancel1.done.Wait();
  EXPECT_EQ(bulk_in()->DeferredCancelCompletionCount(), kReadReqCount);

  // Second CancelAll() fails while the first call's deferred ZX_ERR_CANCELED completions are
  // still pending. Failing CancelEndpoint must not clear the first call's re-arm expectations.
  bulk_in()->set_cancel_all_error(ZX_ERR_IO);
  async_client.StartCancelAllAndSync(cancel2);
  cancel2.done.Wait();
  bulk_in()->set_cancel_all_error(std::nullopt);

  async_client.StartReadAndSync(read2);
  driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment& env) {
    env.usb_fidl().fake_endpoint(kBulkInAddr).FlushDeferredCancelCompletions();
  });
  bulk_in()->WaitForTotalQueued(2 * kReadReqCount);
  bulk_in()->WaitForPendingRequests(kReadReqCount);
  async_client.SyncBarrierGetInfo();
  EXPECT_FALSE(read2.done.signaled());

  bulk_in()->set_defer_cancel_completions(false);
  const std::vector<uint8_t> payload = {0x12, 0x34};
  CompleteBulkInWithPayload(payload);
  read2.done.Wait();
  ASSERT_OK(read2.result.status_value());
  EXPECT_EQ(*read2.result, payload);
}

TEST_F(FtdiDeviceTest, MalformedCompletionsHandledSafely) {
  // --- Bulk IN malformed and out-of-range completions ---
  AsyncSerialClient::PendingRead parked_read;
  AsyncSerialClient::PendingRead oor_offset_read;
  AsyncSerialClient::PendingRead oor_span_read;
  AsyncSerialClient::PendingRead good_read;
  auto async_client = ConnectAsyncSerialClient();
  async_client.StartReadAndSync(parked_read);

  // 1. Untracked vmo_id is ignored without CancelAll or disturbing parked_read, and out-of-range
  //    transfer_size fails parked_read with ZX_ERR_OUT_OF_RANGE and re-queues.
  const size_t in_cancels_before = bulk_in()->CancelAllCount();
  driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment& env) {
    env.usb_fidl().fake_endpoint(kBulkInAddr).SendCompletionWithVmoId(0xDEADBEEFu, ZX_OK, 16);
  });
  CompleteBatch(kBulkInAddr, {
                                 BatchCompletionSpec{
                                     .status = ZX_OK,
                                     .actual_or_data = size_t{16},
                                     .override_transfer_size = kUsbBufSize + 1,
                                 },
                             });

  parked_read.done.Wait();
  EXPECT_STATUS(parked_read.result.status_value(), ZX_ERR_OUT_OF_RANGE);
  bulk_in()->WaitForTotalQueued(kReadReqCount + 1);
  EXPECT_EQ(bulk_in()->CancelAllCount(), in_cancels_before);
  EXPECT_EQ(bulk_in()->TotalQueuedCount(), kReadReqCount + 1);
  EXPECT_EQ(bulk_in()->pending_request_count(), kReadReqCount);

  // 1b. Missing-request and stripped-buffer completions resync active_in_vmos_ via CancelAll
  //     without crashing or failing a parked Read(), and still allow future stall recovery.
  {
    AsyncSerialClient::PendingRead resync_read;
    async_client.StartReadAndSync(resync_read);
    driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment& env) {
      env.usb_fidl().fake_endpoint(kBulkInAddr).SendCompletionWithoutRequest(ZX_OK, 16);
    });
    bulk_in()->WaitForCancelAll(in_cancels_before + 1);
    bulk_in()->WaitForPendingRequests(kReadReqCount);
    async_client.SyncBarrierGetInfo();
    EXPECT_FALSE(resync_read.done.signaled());

    CompleteBatch(kBulkInAddr, {
                                   BatchCompletionSpec{
                                       .status = ZX_OK,
                                       .actual_or_data = size_t{16},
                                       .clear_request_data = true,
                                   },
                                   BatchCompletionSpec{
                                       .status = ZX_OK,
                                       .actual_or_data = size_t{16},
                                       .unset_request_data = true,
                                   },
                                   BatchCompletionSpec{
                                       .status = ZX_OK,
                                       .actual_or_data = size_t{16},
                                       .duplicate_region = true,
                                   },
                               });
    bulk_in()->WaitForCancelAll(in_cancels_before + 2);
    bulk_in()->WaitForPendingRequests(kReadReqCount - 3);
    async_client.SyncBarrierGetInfo();
    EXPECT_FALSE(resync_read.done.signaled());

    // Subsequent bulk-IN stall still reaches ClearEndpointHalt() cleanly despite the 3 dropped
    // malformed requests (no ghost vmo_id left wedging kStallCancelSent).
    usb_state().TakeControlOutCalls();
    CompleteRequest(kBulkInAddr, ZX_ERR_IO_REFUSED, size_t{0});
    resync_read.done.Wait();
    EXPECT_STATUS(resync_read.result.status_value(), ZX_ERR_IO_REFUSED);
    usb_state().WaitForControlOutCalls(1);
    bulk_in()->WaitForPendingRequests(kReadReqCount - 3);
  }

  // 2. Out-of-range region_offset (> mapped.size) fails Read() with ZX_ERR_OUT_OF_RANGE without
  //    triggering CancelAll().
  async_client.StartReadAndSync(oor_offset_read);
  CompleteBatch(kBulkInAddr, {
                                 BatchCompletionSpec{
                                     .status = ZX_OK,
                                     .actual_or_data = size_t{16},
                                     .override_transfer_size = size_t{8},
                                     .override_region_offset = kUsbBufSize + 1,
                                 },
                             });
  oor_offset_read.done.Wait();
  EXPECT_STATUS(oor_offset_read.result.status_value(), ZX_ERR_OUT_OF_RANGE);

  // 3. region.offset + transfer_size > mapped.size with reg_offset <= mapped.size and
  //    transfer_size <= kUsbBufSize (exercises only transfer_size > mapped.size - reg_offset).
  async_client.StartReadAndSync(oor_span_read);
  CompleteBatch(kBulkInAddr, {
                                 BatchCompletionSpec{
                                     .status = ZX_OK,
                                     .actual_or_data = size_t{16},
                                     .override_transfer_size = size_t{16},
                                     .override_region_offset = kUsbBufSize - 8,
                                 },
                             });
  oor_span_read.done.Wait();
  EXPECT_STATUS(oor_span_read.result.status_value(), ZX_ERR_OUT_OF_RANGE);

  // Remaining valid bulk IN requests still deliver data cleanly.
  async_client.StartReadAndSync(good_read);
  const std::vector<uint8_t> good_rx = {0x9A, 0xBC, 0xDE};
  CompleteBulkInWithPayload(good_rx);
  good_read.done.Wait();
  ASSERT_OK(good_read.result.status_value());
  EXPECT_EQ(*good_read.result, good_rx);

  // --- Bulk OUT malformed completions ---
  // 1. Missing request while Write() is pending must fail Write() with ZX_ERR_INTERNAL, cancel
  //    remaining in-flight requests, and return all requests to the pool.
  {
    const size_t cancels_before = bulk_out()->CancelAllCount();
    std::vector<uint8_t> data = MakePattern(64, 0x01, 1);
    AsyncSerialClient::PendingWrite write;
    auto write_client = ConnectAsyncSerialClient();
    write_client.StartWrite(data, write);
    bulk_out()->WaitForPendingRequests(1);

    driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment& env) {
      env.usb_fidl().fake_endpoint(kBulkOutAddr).SendCompletionWithoutRequest(ZX_OK, 64);
    });
    write.done.Wait();
    EXPECT_STATUS(write.status, ZX_ERR_INTERNAL);
    EXPECT_EQ(bulk_out()->CancelAllCount(), cancels_before + 1);
    EXPECT_EQ(bulk_out()->pending_request_count(), 0u);
  }

  // 2. Multi-request Write() receiving a missing-request completion followed in the same batch by
  //    one valid request error must still cancel and drain the remaining in-flight request rather
  //    than skipping CancelAll().
  {
    const size_t cancels_before = bulk_out()->CancelAllCount();
    std::vector<uint8_t> data = MakePattern(2 * kUsbBufSize, 0x05, 1);
    AsyncSerialClient::PendingWrite write;
    auto write_client = ConnectAsyncSerialClient();
    write_client.StartWrite(data, write);
    bulk_out()->WaitForPendingRequests(2);

    CompleteBatch(kBulkOutAddr, {
                                    BatchCompletionSpec{
                                        .status = ZX_OK,
                                        .actual_or_data = size_t{64},
                                        .omit_request = true,
                                    },
                                    BatchCompletionSpec{
                                        .status = ZX_ERR_IO_REFUSED,
                                        .actual_or_data = size_t{0},
                                    },
                                });
    write.done.Wait();
    EXPECT_STATUS(write.status, ZX_ERR_INTERNAL);
    EXPECT_EQ(bulk_out()->CancelAllCount(), cancels_before + 1);
    EXPECT_EQ(bulk_out()->pending_request_count(), 0u);
  }

  // 2. Empty data, unset data, and unknown vmo_id on bulk OUT fail Write() with ZX_ERR_INTERNAL
  //    instead of hanging. (Leaves 1 valid request in the pool.)
  struct OutMalformedCase {
    const char* name;
    BatchCompletionSpec spec;
  };
  const auto kOutCases = std::to_array<OutMalformedCase>({
      {
          .name = "empty data",
          .spec = BatchCompletionSpec{
              .status = ZX_OK,
              .actual_or_data = size_t{64},
              .clear_request_data = true,
          },
      },
      {
          .name = "unset data",
          .spec = BatchCompletionSpec{
              .status = ZX_OK,
              .actual_or_data = size_t{64},
              .unset_request_data = true,
          },
      },
      {
          .name = "unknown vmo_id",
          .spec = BatchCompletionSpec{
              .status = ZX_OK,
              .actual_or_data = size_t{64},
              .override_vmo_id = 0xDEADBEEFu,
          },
      },
  });

  for (const auto& test_case : kOutCases) {
    SCOPED_TRACE(test_case.name);
    std::vector<uint8_t> data = MakePattern(64, 0x44, 1);
    AsyncSerialClient::PendingWrite write;
    auto write_client = ConnectAsyncSerialClient();
    write_client.StartWrite(data, write);
    bulk_out()->WaitForPendingRequests(1);

    CompleteBatch(kBulkOutAddr, {test_case.spec});
    write.done.Wait();
    EXPECT_STATUS(write.status, ZX_ERR_INTERNAL);
    EXPECT_EQ(bulk_out()->pending_request_count(), 0u);
  }

  // Remaining valid bulk OUT request still works cleanly.
  std::vector<uint8_t> final_tx = MakePattern(48, 0x90, 2);
  AsyncSerialClient::PendingWrite good_write;
  auto write_client = ConnectAsyncSerialClient();
  write_client.StartWrite(final_tx, good_write);
  bulk_out()->WaitForPendingRequests(1);
  zx::result<std::vector<uint8_t>> verified_tx = bulk_out()->ReadPendingRequestDataAt(0);
  ASSERT_OK(verified_tx.status_value());
  EXPECT_EQ(*verified_tx, final_tx);
  CompleteRequest(kBulkOutAddr, ZX_OK, final_tx.size());
  good_write.done.Wait();
  EXPECT_OK(good_write.status);
}

TEST_F(FtdiDeviceTest, CreateI2CAddsChildAndStopsCleanly) {
  usb_state().TakeControlOutCalls();

  zx::result ftdi_client_end = driver_test().ConnectThroughDevfs<fuchsia_hardware_ftdi::Device>(
      FtdiDevice::kSerialChildName);
  ASSERT_OK(ftdi_client_end.status_value());
  fidl::WireSyncClient<fuchsia_hardware_ftdi::Device> ftdi_client(std::move(*ftdi_client_end));

  fuchsia_hardware_ftdi::wire::I2cBusLayout layout{.scl = 0, .sda_out = 1, .sda_in = 2};
  fuchsia_hardware_ftdi::wire::I2cDevice i2c_dev{.address = 0x3c};
  ASSERT_OK(ftdi_client->CreateI2C(layout, i2c_dev).status());

  // 1) Mpsse::Sync() writes 0xAB.
  bulk_out()->WaitForPendingRequests(1);
  zx::result<std::vector<uint8_t>> sync_write = bulk_out()->ReadPendingRequestDataAt(0);
  ASSERT_OK(sync_write.status_value());
  ASSERT_EQ(sync_write->size(), 1u);
  EXPECT_EQ(sync_write->at(0), 0xAB);

  // Verify SetBitMode(0, 0) and SetBitMode(0, 2) were sent before MPSSE sync started.
  std::vector<FakeUsbState::ControlOutCall> bitmode_calls = usb_state().TakeControlOutCalls();
  ASSERT_EQ(bitmode_calls.size(), 2u);
  EXPECT_EQ(bitmode_calls[0].request, kFtdiSioSetBitmode);
  EXPECT_EQ(bitmode_calls[0].value, 0x0000);
  EXPECT_EQ(bitmode_calls[1].request, kFtdiSioSetBitmode);
  EXPECT_EQ(bitmode_calls[1].value, 0x0200);

  CompleteRequest(kBulkOutAddr, ZX_OK, sync_write->size());

  // 2) Mpsse::Sync() reads back {0xFA, 0xAB}.
  const std::array<uint8_t, 2> sync_reply = {0xFA, 0xAB};
  CompleteBulkInWithPayload(sync_reply);

  // 3) FtdiI2c::Enable() performs 4 subsequent writes: FlushGpio (6), SetClock (6),
  //    DriveZeroMode (3: {0x9E, 0x07, 0x00}), and WriteIdleToBuf (6).
  constexpr std::array<size_t, 4> kExpectedWriteSizes = {6, 6, 3, 6};
  for (size_t i = 0; i < kExpectedWriteSizes.size(); ++i) {
    bulk_out()->WaitForPendingRequests(1);
    zx::result<std::vector<uint8_t>> data = bulk_out()->ReadPendingRequestDataAt(0);
    ASSERT_OK(data.status_value());
    EXPECT_EQ(data->size(), kExpectedWriteSizes[i]);
    if (i == 2) {
      ASSERT_EQ(data->size(), 3u);
      EXPECT_EQ(data->at(0), 0x9E);
      EXPECT_EQ(data->at(1), 0x07);
      EXPECT_EQ(data->at(2), 0x00);
    }
    CompleteRequest(kBulkOutAddr, ZX_OK, data->size());
  }

  // Synchronize with i2c_dispatcher_ (guaranteed FIFO after Enable() posts on_enable_complete),
  // then run a FIFO barrier on the driver dispatcher via RunInDriverContext() behind
  // async::PostTask(driver_dispatcher, on_enable_complete) so AddChild(kI2cChildName) has
  // completed.
  zx::result i2c_client_end =
      driver_test().Connect<fuchsia_hardware_i2cimpl::Service::Device>(FtdiDevice::kI2cChildName);
  ASSERT_OK(i2c_client_end.status_value());
  fdf::WireSyncClient<fuchsia_hardware_i2cimpl::Device> i2c_client(*std::move(i2c_client_end));
  {
    fdf::Arena arena('TEST');
    auto max_size = i2c_client.buffer(arena)->GetMaxTransferSize();
    ASSERT_OK(max_size.status());
    ASSERT_TRUE(max_size->is_ok());
    EXPECT_EQ(max_size->value()->size, 0x1000u);
  }
  driver_test().RunInDriverContext([](FtdiDevice&) {});

  bool has_i2c_child = driver_test().RunInNodeContext<bool>([](fdf_testing::TestNode& node) {
    return node.children().contains(FtdiDevice::kI2cChildName);
  });
  EXPECT_TRUE(has_i2c_child);

  zx::result metadata = fdf_metadata::GetMetadata<fuchsia_hardware_i2c_businfo::I2CBusMetadata>(
      driver_test().ConnectToDriverSvcDir(), FtdiDevice::kI2cChildName);
  ASSERT_OK(metadata.status_value());
  EXPECT_EQ(metadata->bus_id(), 0u);
  const auto& channels = metadata->channels();
  ASSERT_TRUE(channels.has_value());
  ASSERT_EQ(channels->size(), 1u);
  EXPECT_EQ(channels->at(0).address(), 0x3cu);

  // Duplicate CreateI2C call must be ignored without re-issuing SetBitMode.
  ASSERT_OK(ftdi_client->CreateI2C(layout, i2c_dev).status());
  driver_test().RunInDriverContext([](FtdiDevice&) {});
  EXPECT_TRUE(usb_state().TakeControlOutCalls().empty());

  ASSERT_OK(StopDriver().status_value());
  bulk_in()->WaitForUnbind();
  bulk_out()->WaitForUnbind();
}

TEST_F(FtdiDeviceTest, CreateI2CRejectsInvalidLayoutsAndHandlesFailures) {
  usb_state().TakeControlOutCalls();

  zx::result ftdi_client_end = driver_test().ConnectThroughDevfs<fuchsia_hardware_ftdi::Device>(
      FtdiDevice::kSerialChildName);
  ASSERT_OK(ftdi_client_end.status_value());
  fidl::WireSyncClient<fuchsia_hardware_ftdi::Device> ftdi_client(std::move(*ftdi_client_end));

  fuchsia_hardware_ftdi::wire::I2cDevice i2c_dev{.address = 0x3c};

  // Partially invalid pin layouts (only one pin wrong) must be rejected without calling SetBitMode.
  // Queue all three before the SetBitMode-failure CreateI2C on the same FIDL channel so waiting on
  // the SetBitMode ControlOut call guarantees FIFO dispatch of all four messages.
  for (const fuchsia_hardware_ftdi::wire::I2cBusLayout bad_layout : {
           fuchsia_hardware_ftdi::wire::I2cBusLayout{.scl = 3, .sda_out = 1, .sda_in = 2},
           fuchsia_hardware_ftdi::wire::I2cBusLayout{.scl = 0, .sda_out = 3, .sda_in = 2},
           fuchsia_hardware_ftdi::wire::I2cBusLayout{.scl = 0, .sda_out = 1, .sda_in = 3},
       }) {
    ASSERT_OK(ftdi_client->CreateI2C(bad_layout, i2c_dev).status());
  }

  // SetBitMode failure aborts CreateI2C before starting FtdiI2c and leaves ftdi_i2c_ unset.
  fuchsia_hardware_ftdi::wire::I2cBusLayout valid_layout{.scl = 0, .sda_out = 1, .sda_in = 2};
  usb_state().SetControlOutStatus(kFtdiSioSetBitmode, ZX_ERR_IO);
  ASSERT_OK(ftdi_client->CreateI2C(valid_layout, i2c_dev).status());
  usb_state().WaitForControlOutCalls(1);
  std::vector<FakeUsbState::ControlOutCall> calls = usb_state().TakeControlOutCalls();
  ASSERT_EQ(calls.size(), 1u);
  EXPECT_EQ(calls[0].request, kFtdiSioSetBitmode);
  EXPECT_EQ(bulk_out()->pending_request_count(), 0u);

  // Subsequent CreateI2C with healthy SetBitMode starts FtdiI2c, then fails MPSSE sync cleanly.
  usb_state().SetControlOutStatus(kFtdiSioSetBitmode, ZX_OK);
  libsync::Completion read_exited;
  zx_status_t read_status = ZX_ERR_INTERNAL;
  driver_test().RunInDriverContext([&](FtdiDevice& device) {
    device.SetSerialReadHooksForTesting(nullptr, [&](zx_status_t status) {
      read_status = status;
      read_exited.Signal();
    });
  });

  ASSERT_OK(ftdi_client->CreateI2C(valid_layout, i2c_dev).status());
  bulk_out()->WaitForPendingRequests(1);
  CompleteRequest(kBulkOutAddr, ZX_OK, size_t{1});

  const std::array<uint8_t, 2> bad_sync_reply = {0x00, 0x00};
  CompleteBulkInWithPayload(bad_sync_reply);
  read_exited.Wait();
  EXPECT_OK(read_status);

  // StopDriver() drains i2c_dispatcher_ and confirms no ftdi-i2c child node was published.
  ASSERT_OK(StopDriver().status_value());
  bool has_i2c_child = driver_test().RunInNodeContext<bool>([](fdf_testing::TestNode& node) {
    return node.children().contains(FtdiDevice::kI2cChildName);
  });
  EXPECT_FALSE(has_i2c_child);
  EXPECT_EQ(bulk_out()->pending_request_count(), 0u);
  AssertZeroBanjoDataPathCalls(usb_state());
}

TEST_F(FtdiDeviceTest, StopWhileCreateI2CBlockedInMpsseSync) {
  zx::result ftdi_client_end = driver_test().ConnectThroughDevfs<fuchsia_hardware_ftdi::Device>(
      FtdiDevice::kSerialChildName);
  ASSERT_OK(ftdi_client_end.status_value());
  fidl::WireSyncClient<fuchsia_hardware_ftdi::Device> ftdi_client(std::move(*ftdi_client_end));

  libsync::Completion read_waiting;
  libsync::Completion read_exited;
  zx_status_t read_status = ZX_ERR_INTERNAL;
  driver_test().RunInDriverContext([&](FtdiDevice& device) {
    device.SetSerialReadHooksForTesting([&] { read_waiting.Signal(); },
                                        [&](zx_status_t status) {
                                          read_status = status;
                                          read_exited.Signal();
                                        });
  });

  fuchsia_hardware_ftdi::wire::I2cBusLayout layout{.scl = 0, .sda_out = 1, .sda_in = 2};
  fuchsia_hardware_ftdi::wire::I2cDevice i2c_dev{.address = 0x3c};
  ASSERT_OK(ftdi_client->CreateI2C(layout, i2c_dev).status());

  // Complete Mpsse::Sync()'s 0xAB bulk-OUT write so Enable() proceeds into FtdiSerial::Read(buf,
  // 2).
  bulk_out()->WaitForPendingRequests(1);
  zx::result<std::vector<uint8_t>> sync_write = bulk_out()->ReadPendingRequestDataAt(0);
  ASSERT_OK(sync_write.status_value());
  ASSERT_EQ(sync_write->size(), 1u);
  EXPECT_EQ(sync_write->at(0), 0xAB);
  CompleteRequest(kBulkOutAddr, ZX_OK, sync_write->size());

  // Deliver only 1 of the 2 expected sync bytes so FtdiSerial::Read(buf, 2) consumes it, re-queues
  // the bulk-IN request (proving Enable() is actively inside FtdiSerial::Read()), and blocks
  // waiting for the second byte.
  const std::array<uint8_t, 1> partial_sync = {0xFA};
  CompleteBulkInWithPayload(partial_sync);
  bulk_in()->WaitForTotalQueued(kReadReqCount + 1);
  read_waiting.Wait();

  // StopDriver() must wake FtdiSerial::Read() cleanly without hanging, shut down without
  // publishing "ftdi-i2c", and cancel/close both endpoints.
  ASSERT_OK(StopDriver().status_value());
  read_exited.Wait();
  EXPECT_EQ(read_status, ZX_ERR_CANCELED);

  bool has_i2c_child = driver_test().RunInNodeContext<bool>([](fdf_testing::TestNode& node) {
    return node.children().contains(FtdiDevice::kI2cChildName);
  });
  EXPECT_FALSE(has_i2c_child);
  EXPECT_EQ(bulk_in()->CancelAllCount(), 1u);
  EXPECT_EQ(bulk_out()->CancelAllCount(), 1u);
  EXPECT_EQ(bulk_in()->pending_request_count(), 0u);
  EXPECT_EQ(bulk_out()->pending_request_count(), 0u);
  bulk_in()->WaitForUnbind();
  bulk_out()->WaitForUnbind();
}

TEST_F(FtdiDeviceTest, WriteExhaustedReturnsShouldWaitAndRecovers) {
  std::vector<uint8_t> write1_data = MakePattern(kWriteReqCount * kUsbBufSize, 0x10, 1);
  AsyncSerialClient::PendingWrite write1;
  AsyncSerialClient::PendingCancel cancel;
  auto async_client = ConnectAsyncSerialClient();

  async_client.StartWrite(write1_data, write1);
  bulk_out()->WaitForPendingRequests(kWriteReqCount);

  // Abandon write1 without completing its queued requests so all kWriteReqCount OUT requests
  // remain held by the endpoint server.
  bulk_out()->set_cancel_all_error(ZX_ERR_IO_NOT_PRESENT, /*clear_requests=*/false);
  async_client.StartCancelAllAndSync(cancel);
  write1.done.Wait();
  cancel.done.Wait();
  EXPECT_STATUS(write1.status, ZX_ERR_CANCELED);
  EXPECT_OK(cancel.status);
  EXPECT_EQ(bulk_out()->pending_request_count(), kWriteReqCount);

  // With the entire OUT pool held in flight, a new Write() must return ZX_ERR_SHOULD_WAIT.
  std::vector<uint8_t> small_write = {0xAA, 0xBB};
  EXPECT_STATUS(DoSyncWrite(client(), small_write), ZX_ERR_SHOULD_WAIT);

  // Drain the orphaned requests in a single batch and confirm Write() recovers cleanly.
  bulk_out()->set_cancel_all_error(std::nullopt);
  const size_t wc_before = WriteCompleteCount();
  CompleteBatch(
      kBulkOutAddr,
      std::vector<BatchCompletionSpec>(
          kWriteReqCount, BatchCompletionSpec{.status = ZX_OK, .actual_or_data = kUsbBufSize}));
  WaitForWriteCompleteCount(wc_before + 1);
  EXPECT_EQ(bulk_out()->pending_request_count(), 0u);

  VerifyFullWritePoolHealthy();
}

TEST_F(FtdiDeviceTest, WriteTerminalErrorSkipsCancelAll) {
  std::vector<uint8_t> write_data = MakePattern(2 * kUsbBufSize, 0x33, 5);
  AsyncSerialClient::PendingWrite write;
  auto async_client = ConnectAsyncSerialClient();
  async_client.StartWrite(write_data, write);
  bulk_out()->WaitForPendingRequests(2);

  const size_t cancels_before = bulk_out()->CancelAllCount();
  const size_t wc_before = WriteCompleteCount();
  CompleteRequest(kBulkOutAddr, ZX_ERR_IO_NOT_PRESENT, size_t{0});
  WaitForWriteCompleteCount(wc_before + 1);
  EXPECT_EQ(bulk_out()->CancelAllCount(), cancels_before);
  async_client.SyncBarrierGetInfo();
  EXPECT_FALSE(write.done.signaled());

  CompleteRequest(kBulkOutAddr, ZX_ERR_IO_NOT_PRESENT, size_t{0});
  write.done.Wait();
  WaitForWriteCompleteCount(wc_before + 2);
  EXPECT_STATUS(write.status, ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(bulk_out()->CancelAllCount(), cancels_before);
  EXPECT_EQ(bulk_out()->pending_request_count(), 0u);

  VerifyFullWritePoolHealthy();
}

TEST_F(FtdiDeviceTest, WriteAndCancelAllAbortOnNonTerminalCancelError) {
  auto async_client = ConnectAsyncSerialClient();

  // 1. WriteComplete() encountering ZX_ERR_IO from CancelAll() aborts write_context_ instead of
  //    wedging subsequent Write() calls.
  {
    usb_state().TakeControlOutCalls();
    std::vector<uint8_t> write_data = MakePattern(2 * kUsbBufSize, 0x22, 3);
    AsyncSerialClient::PendingWrite write;
    async_client.StartWrite(write_data, write);
    bulk_out()->WaitForPendingRequests(2);

    bulk_out()->set_cancel_all_error(ZX_ERR_IO, /*clear_requests=*/false);
    CompleteRequest(kBulkOutAddr, ZX_ERR_IO_REFUSED, size_t{0});
    write.done.Wait();
    EXPECT_STATUS(write.status, ZX_ERR_IO_REFUSED);
    EXPECT_EQ(bulk_out()->pending_request_count(), 1u);

    bulk_out()->set_cancel_all_error(std::nullopt);
    driver_test().RunInDriverContext([](FtdiDevice&) {});
    const size_t wc_before = WriteCompleteCount();
    CompleteRequest(kBulkOutAddr, ZX_ERR_IO_REFUSED, size_t{0});
    EXPECT_EQ(bulk_out()->pending_request_count(), 0u);
    usb_state().WaitForControlOutCalls(1);
    WaitForWriteCompleteCount(wc_before + 1);
  }

  // 2. CancelAll() encountering ZX_ERR_IO from bulk OUT CancelAll() still completes both Write()
  //    and CancelAll(), allowing subsequent CancelAll() and Write() calls to proceed.
  {
    std::vector<uint8_t> write_data = MakePattern(64, 0x44, 1);
    AsyncSerialClient::PendingWrite write;
    AsyncSerialClient::PendingCancel cancel;
    async_client.StartWrite(write_data, write);
    bulk_out()->WaitForPendingRequests(1);

    bulk_out()->set_cancel_all_error(ZX_ERR_IO, /*clear_requests=*/false);
    async_client.StartCancelAllAndSync(cancel);
    write.done.Wait();
    cancel.done.Wait();
    EXPECT_STATUS(write.status, ZX_ERR_CANCELED);
    EXPECT_OK(cancel.status);

    bulk_out()->set_cancel_all_error(std::nullopt);
    driver_test().RunInDriverContext([](FtdiDevice&) {});
    const size_t wc_before = WriteCompleteCount();
    CompleteRequest(kBulkOutAddr, ZX_OK, write_data.size());
    WaitForWriteCompleteCount(wc_before + 1);
    EXPECT_EQ(bulk_out()->pending_request_count(), 0u);
    VerifyFullWritePoolHealthy();
  }
}

TEST_F(FtdiDeviceTest, ReadCompleteUnparkedShortAndErrorPacketsHandled) {
  const size_t total_before = bulk_in()->TotalQueuedCount();

  // Complete a 0-byte packet, a 1-byte short packet, and an endpoint error with NO Read() parked.
  CompleteRequest(kBulkInAddr, ZX_OK, size_t{0});
  CompleteRequest(kBulkInAddr, ZX_OK, std::vector<uint8_t>{0x01});
  CompleteRequest(kBulkInAddr, ZX_ERR_IO, size_t{0});
  bulk_in()->WaitForTotalQueued(total_before + 3);
  EXPECT_EQ(bulk_in()->pending_request_count(), kReadReqCount);

  // Subsequent parked Read() still blocks until real payload arrives (no stale error/data
  // buffered).
  AsyncSerialClient::PendingRead read;
  auto async_client = ConnectAsyncSerialClient();
  async_client.StartReadAndSync(read);
  EXPECT_FALSE(read.done.signaled());

  const std::vector<uint8_t> payload = {'o', 'k'};
  CompleteBulkInWithPayload(payload);
  read.done.Wait();
  ASSERT_OK(read.result.status_value());
  EXPECT_EQ(*read.result, payload);
}

TEST_F(FtdiDeviceTest, BulkInStallClearsHaltAndRecovers) {
  auto async_client = ConnectAsyncSerialClient();
  usb_state().TakeControlOutCalls();

  // 1. Successful ClearEndpointHalt() drains all in-flight bulk IN requests, issues
  //    CLEAR_FEATURE(ENDPOINT_HALT), and re-arms all kReadReqCount requests.
  {
    AsyncSerialClient::PendingRead stalled_read;
    async_client.StartReadAndSync(stalled_read);

    CompleteRequest(kBulkInAddr, ZX_ERR_IO_REFUSED, size_t{0});
    stalled_read.done.Wait();
    EXPECT_STATUS(stalled_read.result.status_value(), ZX_ERR_IO_REFUSED);

    bulk_in()->WaitForTotalQueued(2 * kReadReqCount);
    bulk_in()->WaitForPendingRequests(kReadReqCount);

    std::vector<FakeUsbState::ControlOutCall> calls = usb_state().TakeControlOutCalls();
    ASSERT_EQ(calls.size(), 1u);
    EXPECT_EQ(calls[0].request_type, kStandardEndpointOut);
    EXPECT_EQ(calls[0].request, fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature));
    EXPECT_EQ(calls[0].value, fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt));
    EXPECT_EQ(calls[0].index, kBulkInAddr);

    AsyncSerialClient::PendingRead recovered_read;
    async_client.StartReadAndSync(recovered_read);
    const std::vector<uint8_t> payload = {0x42, 0x43};
    CompleteBulkInWithPayload(payload);
    recovered_read.done.Wait();
    ASSERT_OK(recovered_read.result.status_value());
    EXPECT_EQ(*recovered_read.result, payload);
    bulk_in()->WaitForTotalQueued((2 * kReadReqCount) + 1);
  }

  // 2. If CLEAR_FEATURE(ENDPOINT_HALT) fails, stalled requests are parked instead of spinning, and
  //    a subsequent Read() fails with ZX_ERR_BAD_STATE instead of hanging.
  {
    usb_state().TakeControlOutCalls();
    const size_t total_before = bulk_in()->TotalQueuedCount();
    usb_state().SetControlOutStatus(fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature),
                                    ZX_ERR_IO);

    AsyncSerialClient::PendingRead stalled_read;
    async_client.StartReadAndSync(stalled_read);

    CompleteRequest(kBulkInAddr, ZX_ERR_IO_REFUSED, size_t{0});
    stalled_read.done.Wait();
    EXPECT_STATUS(stalled_read.result.status_value(), ZX_ERR_IO_REFUSED);

    usb_state().WaitForControlOutCalls(1);
    driver_test().RunInDriverContext([](FtdiDevice&) {});
    driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment&) {});
    EXPECT_EQ(bulk_in()->pending_request_count(), 0u);
    EXPECT_EQ(bulk_in()->TotalQueuedCount(), total_before);
    EXPECT_STATUS(DoSyncRead(client()).status_value(), ZX_ERR_BAD_STATE);

    FtdiSerial* serial = nullptr;
    driver_test().RunInDriverContext([&](FtdiDevice& dev) { serial = &dev; });
    ASSERT_NE(serial, nullptr);
    uint8_t buf[1] = {};
    EXPECT_STATUS(serial->Read(buf, sizeof(buf)), ZX_ERR_BAD_STATE);
  }
}

TEST_F(FtdiDeviceTest, BulkInResetEndpointNotSupportedFailsHaltRecovery) {
  usb_state().TakeControlOutCalls();
  usb_state().TakeResetEndpointCalls();
  usb_state().SetResetEndpointStatus(ZX_ERR_NOT_SUPPORTED);

  const size_t rc_before = ReadCompleteCount();
  CompleteRequest(kBulkInAddr, ZX_ERR_IO_REFUSED, size_t{0});
  usb_state().WaitForResetEndpointCalls(1);
  WaitForReadCompleteCount(rc_before + 2);
  driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment&) {});
  EXPECT_EQ(usb_state().TakeResetEndpointCalls(), std::vector<uint8_t>{kBulkInAddr});
  EXPECT_TRUE(usb_state().TakeControlOutCalls().empty());
  EXPECT_EQ(bulk_in()->pending_request_count(), 0u);
  EXPECT_STATUS(DoSyncRead(client()).status_value(), ZX_ERR_BAD_STATE);

  FtdiSerial* serial = nullptr;
  driver_test().RunInDriverContext([&](FtdiDevice& dev) { serial = &dev; });
  ASSERT_NE(serial, nullptr);
  uint8_t buf[1] = {};
  EXPECT_STATUS(serial->Read(buf, sizeof(buf)), ZX_ERR_BAD_STATE);
}

TEST_F(FtdiDeviceTest, BulkInTerminalStallCancelFailsReadsWithBadState) {
  // Terminal CancelEndpoint() failure during stall recovery leaves uncompleted requests in
  // bulk_in, yet Read() and FtdiSerial::Read() must fail fast with ZX_ERR_BAD_STATE.
  bulk_in()->set_cancel_all_error(ZX_ERR_IO_NOT_PRESENT, /*clear_requests=*/false);
  const size_t rc_before = ReadCompleteCount();
  CompleteRequest(kBulkInAddr, ZX_ERR_IO_REFUSED, size_t{0});
  bulk_in()->WaitForCancelAll(1);
  WaitForReadCompleteCount(rc_before + 1);
  EXPECT_EQ(bulk_in()->pending_request_count(), kReadReqCount - 1);

  EXPECT_STATUS(DoSyncRead(client()).status_value(), ZX_ERR_BAD_STATE);

  FtdiSerial* serial = nullptr;
  driver_test().RunInDriverContext([&](FtdiDevice& dev) { serial = &dev; });
  ASSERT_NE(serial, nullptr);
  uint8_t buf[1] = {};
  EXPECT_STATUS(serial->Read(buf, sizeof(buf)), ZX_ERR_BAD_STATE);

  bulk_in()->set_cancel_all_error(std::nullopt);
}

TEST_F(FtdiDeviceTest, BulkInFailedHaltRecoveryParksBufferedRequeueAndFailsSerialReadFast) {
  // Buffer 1 byte in completed_reads_queue_.
  const size_t rc_before = ReadCompleteCount();
  CompleteBulkInWithPayload(std::vector<uint8_t>{0x7A});
  WaitForReadCompleteCount(rc_before + 1);

  usb_state().TakeControlOutCalls();
  usb_state().SetControlOutStatus(fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature),
                                  ZX_ERR_IO);

  // Stall the remaining kReadReqCount - 1 in-flight requests so halt recovery runs and fails.
  CompleteRequest(kBulkInAddr, ZX_ERR_IO_REFUSED, size_t{0});
  usb_state().WaitForControlOutCalls(1);
  WaitForReadCompleteCount(rc_before + 3);
  driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment&) {});
  EXPECT_EQ(bulk_in()->pending_request_count(), 0u);
  const size_t queued_before_read = bulk_in()->TotalQueuedCount();

  FtdiSerial* serial = nullptr;
  driver_test().RunInDriverContext([&](FtdiDevice& dev) { serial = &dev; });
  ASSERT_NE(serial, nullptr);
  uint8_t buf[2] = {};
  EXPECT_STATUS(serial->Read(buf, sizeof(buf)), ZX_ERR_BAD_STATE);
  EXPECT_EQ(buf[0], 0x7Au);

  // Sync both dispatchers so any posted re-queue task and resulting FIDL QueueRequests() have
  // executed before asserting counts.
  driver_test().RunInDriverContext([](FtdiDevice&) {});
  driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment&) {});
  EXPECT_EQ(bulk_in()->pending_request_count(), 0u);
  EXPECT_EQ(bulk_in()->TotalQueuedCount(), queued_before_read);
}

TEST_F(FtdiDeviceTest, BulkInResyncGhostsDoNotBlockBadStateWhenLiveRequestsPark) {
  auto async_client = ConnectAsyncSerialClient();

  // Drop 3 malformed completions so 3 ghost VMO IDs remain in resync_in_vmos_ while the
  // remaining kReadReqCount - 3 live requests are canceled and re-queued.
  CompleteBatch(kBulkInAddr, {
                                 BatchCompletionSpec{
                                     .status = ZX_OK,
                                     .actual_or_data = size_t{16},
                                     .clear_request_data = true,
                                 },
                                 BatchCompletionSpec{
                                     .status = ZX_OK,
                                     .actual_or_data = size_t{16},
                                     .unset_request_data = true,
                                 },
                                 BatchCompletionSpec{
                                     .status = ZX_OK,
                                     .actual_or_data = size_t{16},
                                     .duplicate_region = true,
                                 },
                             });
  bulk_in()->WaitForCancelAll(1);
  bulk_in()->WaitForPendingRequests(kReadReqCount - 3);

  // Park a Read() and fail all remaining live requests with permanent errors (no
  // ClearEndpointHalt). Even though 3 ghost VMO IDs stay in resync_in_vmos_, Read() and
  // FtdiSerial::Read() must fail fast with ZX_ERR_BAD_STATE rather than wedging.
  AsyncSerialClient::PendingRead park_read;
  async_client.StartReadAndSync(park_read);
  std::vector<BatchCompletionSpec> park_specs(kReadReqCount - 3, BatchCompletionSpec{
                                                                     .status = ZX_ERR_INTERNAL,
                                                                     .actual_or_data = size_t{0},
                                                                 });
  CompleteBatch(kBulkInAddr, std::move(park_specs));
  park_read.done.Wait();
  EXPECT_STATUS(park_read.result.status_value(), ZX_ERR_INTERNAL);
  EXPECT_EQ(bulk_in()->pending_request_count(), 0u);

  EXPECT_STATUS(DoSyncRead(client()).status_value(), ZX_ERR_BAD_STATE);

  FtdiSerial* serial = nullptr;
  driver_test().RunInDriverContext([&](FtdiDevice& dev) { serial = &dev; });
  ASSERT_NE(serial, nullptr);
  uint8_t buf[1] = {};
  EXPECT_STATUS(serial->Read(buf, sizeof(buf)), ZX_ERR_BAD_STATE);
}

TEST_F(FtdiDeviceTest, BulkInResyncNonTerminalCancelFailureDoesNotWedgeLiveDrain) {
  auto async_client = ConnectAsyncSerialClient();
  bulk_in()->set_cancel_all_error(ZX_ERR_IO, /*clear_requests=*/false);

  // Trigger a resync with 1 malformed completion while kReadReqCount - 1 live requests stay active,
  // and fail the resync CancelAll() call with a non-terminal status. The ghost vmo_id must stay
  // retired in resync_in_vmos_ rather than returning to active_in_vmos_.
  CompleteBatch(kBulkInAddr, {BatchCompletionSpec{
                                 .status = ZX_OK,
                                 .actual_or_data = size_t{16},
                                 .clear_request_data = true,
                             }});
  bulk_in()->WaitForCancelAll(1);
  bulk_in()->set_cancel_all_error(std::nullopt);

  // When one remaining resync-tracked request completes with ZX_ERR_IO_REFUSED while
  // active_in_vmos_ is empty, stall recovery must still issue CancelAll() for the rest of
  // resync_in_vmos_ and then ClearEndpointHalt() + re-arm cleanly.
  usb_state().TakeControlOutCalls();
  AsyncSerialClient::PendingRead stall_read;
  async_client.StartReadAndSync(stall_read);
  CompleteRequest(kBulkInAddr, ZX_ERR_IO_REFUSED, size_t{0});
  stall_read.done.Wait();
  EXPECT_STATUS(stall_read.result.status_value(), ZX_ERR_IO_REFUSED);
  bulk_in()->WaitForCancelAll(2);
  usb_state().WaitForControlOutCalls(1);
  bulk_in()->WaitForPendingRequests(kReadReqCount - 1);
}

TEST_F(FtdiDeviceTest, BulkInSecondMalformedCompletionWhileActiveEmptyDecrementsResyncMin) {
  auto async_client = ConnectAsyncSerialClient();
  bulk_in()->set_cancel_all_error(ZX_ERR_IO, /*clear_requests=*/false);

  // Batch 1 drains active_in_vmos_ into resync_in_vmos_ (resync_min_expected_responses_ =
  // kReadReqCount - 1) while active_in_vmos_ becomes empty.
  CompleteBatch(kBulkInAddr, {BatchCompletionSpec{
                                 .status = ZX_OK,
                                 .actual_or_data = size_t{16},
                                 .clear_request_data = true,
                             }});
  bulk_in()->WaitForCancelAll(1);
  bulk_in()->set_cancel_all_error(std::nullopt);

  // Batch 2 arrives while active_in_vmos_ is empty and has another unidentified malformed
  // completion. It must still decrement resync_min_expected_responses_ so subsequent drain of the
  // remaining kReadReqCount - 2 live requests reaches ClearEndpointHalt().
  usb_state().TakeControlOutCalls();
  AsyncSerialClient::PendingRead stall_read;
  async_client.StartReadAndSync(stall_read);
  std::vector<BatchCompletionSpec> batch2;
  batch2.push_back(BatchCompletionSpec{
      .status = ZX_OK,
      .actual_or_data = size_t{16},
      .unset_request_data = true,
  });
  for (size_t i = 0; i < kReadReqCount - 2; ++i) {
    batch2.push_back(BatchCompletionSpec{
        .status = ZX_ERR_IO_REFUSED,
        .actual_or_data = size_t{0},
    });
  }
  CompleteBatch(kBulkInAddr, std::move(batch2));
  stall_read.done.Wait();
  EXPECT_STATUS(stall_read.result.status_value(), ZX_ERR_IO_REFUSED);
  usb_state().WaitForControlOutCalls(1);
  bulk_in()->WaitForPendingRequests(kReadReqCount - 2);
}

TEST_F(FtdiDeviceTest, WriteStaleMalformedCompletionUnblocksClearHaltAndSubsequentWrite) {
  auto async_client = ConnectAsyncSerialClient();
  std::vector<uint8_t> write_data = MakePattern(3 * kUsbBufSize, 0x41, 1);
  bulk_out()->set_cancel_all_error(ZX_ERR_IO, /*clear_requests=*/false);

  AsyncSerialClient::PendingWrite failed_write;
  async_client.StartWrite(write_data, failed_write);
  bulk_out()->WaitForPendingRequests(3);

  // Fail request 1 with ZX_ERR_IO_REFUSED while CancelAll() fails non-terminally, leaving 2 VMO
  // IDs in stale_out_vmo_ids_ and pending_bulk_out_halt_clear_ = true.
  CompleteRequest(kBulkOutAddr, ZX_ERR_IO_REFUSED, size_t{0});
  bulk_out()->WaitForCancelAll(1);
  failed_write.done.Wait();
  EXPECT_STATUS(failed_write.status, ZX_ERR_IO_REFUSED);
  bulk_out()->set_cancel_all_error(std::nullopt);

  // While stale bulk-OUT requests remain in flight, new writes must fail fast with
  // ZX_ERR_SHOULD_WAIT.
  std::vector<uint8_t> blocked_data = MakePattern(8, 0x10, 1);
  EXPECT_STATUS(DoSyncWrite(client(), blocked_data), ZX_ERR_SHOULD_WAIT);

  // Deliver 1 valid stale completion and 1 unrecoverable malformed stale completion (without
  // request). Accounting for the malformed completion must drain stale_out_vmo_ids_, trigger
  // ClearEndpointHalt(bulk_out_addr_), and unblock subsequent writes.
  usb_state().TakeControlOutCalls();
  const size_t wc_before = WriteCompleteCount();
  CompleteBatch(kBulkOutAddr, {
                                  BatchCompletionSpec{
                                      .status = ZX_OK,
                                      .actual_or_data = kUsbBufSize,
                                  },
                                  BatchCompletionSpec{
                                      .status = ZX_ERR_INTERNAL,
                                      .actual_or_data = size_t{0},
                                      .clear_request_data = true,
                                  },
                              });
  WaitForWriteCompleteCount(wc_before + 1);
  usb_state().WaitForControlOutCalls(1);

  std::vector<uint8_t> recovery_data = MakePattern(16, 0x55, 1);
  AsyncSerialClient::PendingWrite recovery_write;
  async_client.StartWrite(recovery_data, recovery_write);
  bulk_out()->WaitForPendingRequests(1);
  CompleteRequest(kBulkOutAddr, ZX_OK, recovery_data.size());
  recovery_write.done.Wait();
  EXPECT_OK(recovery_write.status);
}

TEST_F(FtdiDeviceTest, BulkInResyncSplitBatchStallDrainsAllBeforeClearEndpointHalt) {
  auto async_client = ConnectAsyncSerialClient();
  bulk_in()->set_defer_cancel_completions(true);
  driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment& env) {
    env.usb_fidl().fake_endpoint(kBulkInAddr).SendCompletionWithoutRequest(ZX_OK, 16);
  });
  bulk_in()->WaitForCancelAll(1);
  EXPECT_EQ(bulk_in()->DeferredCancelCompletionCount(), kReadReqCount);

  usb_state().TakeControlOutCalls();

  // Park a Read() and deliver the first completion from resync_in_vmos_ with ZX_ERR_IO_REFUSED
  // while the other kReadReqCount - 1 completions remain pending in a later batch. Waiting for
  // stall_read proves ReadComplete() processed the first batch before verifying ClearEndpointHalt()
  // waited for the rest to drain.
  AsyncSerialClient::PendingRead stall_read;
  async_client.StartReadAndSync(stall_read);
  driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment& env) {
    env.usb_fidl().fake_endpoint(kBulkInAddr).FlushDeferredCancelCompletions(1, ZX_ERR_IO_REFUSED);
  });
  stall_read.done.Wait();
  EXPECT_STATUS(stall_read.result.status_value(), ZX_ERR_IO_REFUSED);
  EXPECT_TRUE(usb_state().TakeControlOutCalls().empty());

  const size_t queued_before_drain = bulk_in()->TotalQueuedCount();
  driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment& env) {
    env.usb_fidl().fake_endpoint(kBulkInAddr).FlushDeferredCancelCompletions();
  });
  usb_state().WaitForControlOutCalls(1);
  bulk_in()->WaitForTotalQueued(queued_before_drain + kReadReqCount);
  EXPECT_EQ(bulk_in()->pending_request_count(), kReadReqCount);

  bulk_in()->set_defer_cancel_completions(false);
}

TEST_F(FtdiDeviceTest, BulkInConcurrentSerialReadSurvivesInProgressClearEndpointHalt) {
  usb_state().TakeControlOutCalls();
  libsync::Completion clear_halt_entered;
  libsync::Completion clear_halt_release;
  usb_state().SetControlOutGate(fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature),
                                [&] {
                                  clear_halt_entered.Signal();
                                  clear_halt_release.Wait();
                                });

  // Buffer 1 byte so FtdiSerial::Read(buf, 2) enters the wait loop before stall recovery starts.
  const size_t rc_before = ReadCompleteCount();
  CompleteBulkInWithPayload(std::vector<uint8_t>{0x31});
  WaitForReadCompleteCount(rc_before + 1);

  FtdiDevice* device = nullptr;
  FtdiSerial* serial = nullptr;
  driver_test().RunInDriverContext([&](FtdiDevice& dev) {
    device = &dev;
    serial = &dev;
  });
  ASSERT_NE(device, nullptr);
  ASSERT_NE(serial, nullptr);

  // Phase 1: FtdiSerial::Read() already in its wait loop across ClearEndpointHalt() recovers
  // cleanly instead of spuriously failing.
  uint8_t rx_buf[2] = {};
  zx_status_t read_status = ZX_ERR_INTERNAL;
  libsync::Completion read1_waiting;
  libsync::Completion read_done;
  device->SetSerialReadHooksForTesting([&] { read1_waiting.Signal(); }, nullptr);
  std::thread reader([&] {
    read_status = serial->Read(rx_buf, sizeof(rx_buf));
    read_done.Signal();
    read1_waiting.Signal();
  });
  bulk_in()->WaitForTotalQueued(kReadReqCount + 1);
  read1_waiting.Wait();
  device->SetSerialReadHooksForTesting({}, {});

  CompleteRequest(kBulkInAddr, ZX_ERR_IO_REFUSED, size_t{0});
  clear_halt_entered.Wait();
  EXPECT_FALSE(read_done.signaled());

  usb_state().SetControlOutGate(fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature),
                                {});
  clear_halt_release.Signal();

  bulk_in()->WaitForTotalQueued((2 * kReadReqCount) + 1);
  bulk_in()->WaitForPendingRequests(kReadReqCount);
  EXPECT_FALSE(read_done.signaled());

  CompleteBulkInWithPayload(std::vector<uint8_t>{0x32});
  read_done.Wait();
  reader.join();
  EXPECT_OK(read_status);
  EXPECT_EQ(rx_buf[0], 0x31);
  EXPECT_EQ(rx_buf[1], 0x32);
  bulk_in()->WaitForTotalQueued((2 * kReadReqCount) + 2);
  bulk_in()->WaitForPendingRequests(kReadReqCount);

  // Phase 2: FtdiSerial::Read() entering while ClearEndpointHalt() is actively in progress
  // (kClearingHalt) does NOT fail fast with ZX_ERR_BAD_STATE.
  libsync::Completion clear_halt2_entered;
  libsync::Completion clear_halt2_release;
  usb_state().SetControlOutGate(fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature),
                                [&] {
                                  clear_halt2_entered.Signal();
                                  clear_halt2_release.Wait();
                                });

  CompleteRequest(kBulkInAddr, ZX_ERR_IO_REFUSED, size_t{0});
  clear_halt2_entered.Wait();

  uint8_t rx_buf2[1] = {};
  zx_status_t read2_status = ZX_ERR_INTERNAL;
  libsync::Completion read2_waiting;
  libsync::Completion read2_done;
  device->SetSerialReadHooksForTesting([&] { read2_waiting.Signal(); }, nullptr);
  std::thread reader2([&] {
    read2_status = serial->Read(rx_buf2, sizeof(rx_buf2));
    read2_done.Signal();
    read2_waiting.Signal();
  });
  read2_waiting.Wait();
  EXPECT_FALSE(read2_done.signaled());

  device->SetSerialReadHooksForTesting({}, {});
  usb_state().SetControlOutGate(fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature),
                                {});
  clear_halt2_release.Signal();

  bulk_in()->WaitForTotalQueued((3 * kReadReqCount) + 2);
  bulk_in()->WaitForPendingRequests(kReadReqCount);
  EXPECT_FALSE(read2_done.signaled());

  CompleteBulkInWithPayload(std::vector<uint8_t>{0x33});
  read2_done.Wait();
  reader2.join();

  EXPECT_OK(read2_status);
  EXPECT_EQ(rx_buf2[0], 0x33);
}

TEST_F(FtdiDeviceTest, UnexpectedBulkOutUnbindAllowsSubsequentBulkInDrainToPool) {
  auto async_client = ConnectAsyncSerialClient();
  AsyncSerialClient::PendingRead parked_read;
  async_client.StartReadAndSync(parked_read);

  driver_test().RunInEnvironmentTypeContext(
      [](FtdiTestEnvironment& env) { env.usb_fidl().fake_endpoint(kBulkOutAddr).Disconnect(); });
  parked_read.done.Wait();
  EXPECT_STATUS(parked_read.result.status_value(), ZX_ERR_IO_NOT_PRESENT);

  // Subsequent bulk-IN completions arriving while endpoints_unbound_ is true must still match
  // active_in_vmos_ and return to bulk_in_ep_'s free pool without re-queueing.
  size_t in_flight_before = 0;
  driver_test().RunInDriverContext(
      [&](FtdiDevice& dev) { in_flight_before = dev.GetBulkInInFlightCountForTesting(); });
  EXPECT_EQ(in_flight_before, kReadReqCount);

  const size_t rc_before = ReadCompleteCount();
  const size_t queued_before = bulk_in()->TotalQueuedCount();
  CompleteBulkInWithPayload(std::vector<uint8_t>{0x5A});
  WaitForReadCompleteCount(rc_before + 1);
  driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment&) {});
  EXPECT_EQ(bulk_in()->TotalQueuedCount(), queued_before);
  EXPECT_EQ(bulk_in()->pending_request_count(), kReadReqCount - 1);

  size_t in_flight_after = 0;
  driver_test().RunInDriverContext(
      [&](FtdiDevice& dev) { in_flight_after = dev.GetBulkInInFlightCountForTesting(); });
  EXPECT_EQ(in_flight_after, kReadReqCount - 1);
}

TEST_F(FtdiDeviceTest, BulkOutStallClearsHaltAfterDrain) {
  auto async_client = ConnectAsyncSerialClient();
  usb_state().TakeControlOutCalls();

  // 1. Clean drain: ZX_ERR_IO_REFUSED cancels remaining requests and clears bulk-OUT halt before
  //    completing Write().
  {
    std::vector<uint8_t> write_data = MakePattern(2 * kUsbBufSize, 0x11, 3);
    AsyncSerialClient::PendingWrite write;
    async_client.StartWrite(write_data, write);
    bulk_out()->WaitForPendingRequests(2);

    CompleteRequest(kBulkOutAddr, ZX_ERR_IO_REFUSED, size_t{0});
    write.done.Wait();
    EXPECT_STATUS(write.status, ZX_ERR_IO_REFUSED);
    EXPECT_EQ(bulk_out()->pending_request_count(), 0u);

    std::vector<FakeUsbState::ControlOutCall> calls = usb_state().TakeControlOutCalls();
    ASSERT_EQ(calls.size(), 1u);
    EXPECT_EQ(calls[0].request_type, kStandardEndpointOut);
    EXPECT_EQ(calls[0].request, fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature));
    EXPECT_EQ(calls[0].value, fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt));
    EXPECT_EQ(calls[0].index, kBulkOutAddr);

    VerifyFullWritePoolHealthy();
  }

  // 2. Deferred drain: if CancelAll() fails with ZX_ERR_IO leaving an orphaned request in flight,
  //    subsequent Write() returns ZX_ERR_SHOULD_WAIT until the orphan drains and halt clears.
  {
    usb_state().TakeControlOutCalls();
    std::vector<uint8_t> write_data = MakePattern(2 * kUsbBufSize, 0x22, 5);
    AsyncSerialClient::PendingWrite write;
    async_client.StartWrite(write_data, write);
    bulk_out()->WaitForPendingRequests(2);

    bulk_out()->set_cancel_all_error(ZX_ERR_IO, /*clear_requests=*/false);
    CompleteRequest(kBulkOutAddr, ZX_ERR_IO_REFUSED, size_t{0});
    write.done.Wait();
    EXPECT_STATUS(write.status, ZX_ERR_IO_REFUSED);
    EXPECT_EQ(bulk_out()->pending_request_count(), 1u);
    EXPECT_TRUE(usb_state().TakeControlOutCalls().empty());

    std::vector<uint8_t> retry_data = {0x01, 0x02};
    EXPECT_STATUS(DoSyncWrite(client(), retry_data), ZX_ERR_SHOULD_WAIT);

    bulk_out()->set_cancel_all_error(std::nullopt);
    CompleteRequest(kBulkOutAddr, ZX_ERR_CANCELED, size_t{0});
    usb_state().WaitForControlOutCalls(1);
    std::vector<FakeUsbState::ControlOutCall> calls = usb_state().TakeControlOutCalls();
    ASSERT_EQ(calls.size(), 1u);
    EXPECT_EQ(calls[0].request, fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature));
    EXPECT_EQ(calls[0].index, kBulkOutAddr);

    VerifyFullWritePoolHealthy();
  }

  // 3. Delayed ZX_ERR_IO_REFUSED completion arriving after CancelAll() cleared write_context_ and
  //    stale_out_vmo_ids_ still triggers ClearEndpointHalt(kBulkOutAddr).
  {
    usb_state().TakeControlOutCalls();
    const size_t cancels_before = bulk_out()->CancelAllCount();
    std::vector<uint8_t> write_data = MakePattern(64, 0x33, 1);
    AsyncSerialClient::PendingWrite write;
    AsyncSerialClient::PendingCancel cancel;
    async_client.StartWrite(write_data, write);
    bulk_out()->WaitForPendingRequests(1);

    bulk_out()->set_defer_cancel_completions(true);
    bulk_out()->SetNextCancelStatus(ZX_ERR_IO_REFUSED, 0);
    async_client.StartCancelAllAndSync(cancel);
    bulk_out()->WaitForCancelAll(cancels_before + 1);

    driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment& env) {
      env.usb_fidl().fake_endpoint(kBulkOutAddr).SendCompletionWithoutRequest(ZX_OK, 64);
    });
    write.done.Wait();
    cancel.done.Wait();
    EXPECT_TRUE(usb_state().TakeControlOutCalls().empty());

    driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment& env) {
      env.usb_fidl().fake_endpoint(kBulkOutAddr).FlushDeferredCancelCompletions();
    });
    usb_state().WaitForControlOutCalls(1);
    std::vector<FakeUsbState::ControlOutCall> calls = usb_state().TakeControlOutCalls();
    ASSERT_EQ(calls.size(), 1u);
    EXPECT_EQ(calls[0].request, fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature));
    EXPECT_EQ(calls[0].index, kBulkOutAddr);

    bulk_out()->set_defer_cancel_completions(false);
    VerifyFullWritePoolHealthy();
  }

  // 4. Subsequent Write() hitting ZX_ERR_IO_REFUSED while prior stale_out_vmo_ids_ are still
  //    in flight latches pending_bulk_out_halt_clear_ so halt clears once stale IDs drain.
  {
    usb_state().TakeControlOutCalls();
    std::vector<uint8_t> write_data = MakePattern(2 * kUsbBufSize, 0x44, 5);
    AsyncSerialClient::PendingWrite write1;
    async_client.StartWrite(write_data, write1);
    bulk_out()->WaitForPendingRequests(2);

    bulk_out()->set_cancel_all_error(ZX_ERR_IO, /*clear_requests=*/false);
    CompleteRequest(kBulkOutAddr, ZX_ERR_IO, size_t{0});
    write1.done.Wait();
    EXPECT_STATUS(write1.status, ZX_ERR_IO);
    EXPECT_EQ(bulk_out()->pending_request_count(), 1u);
    bulk_out()->set_cancel_all_error(std::nullopt);
    EXPECT_TRUE(usb_state().TakeControlOutCalls().empty());

    std::vector<uint8_t> write2_data = {0x55, 0x66};
    AsyncSerialClient::PendingWrite write2;
    async_client.StartWrite(write2_data, write2);
    bulk_out()->WaitForPendingRequests(2);

    // Complete write2's single request (back of queue) with ZX_ERR_IO_REFUSED while write1's
    // orphan remains in stale_out_vmo_ids_. ClearEndpointHalt must wait until the orphan drains.
    driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment& env) {
      env.usb_fidl().fake_endpoint(kBulkOutAddr).CompleteBackRequest(ZX_ERR_IO_REFUSED, 0);
    });
    write2.done.Wait();
    EXPECT_STATUS(write2.status, ZX_ERR_IO_REFUSED);
    EXPECT_EQ(bulk_out()->pending_request_count(), 1u);
    EXPECT_TRUE(usb_state().TakeControlOutCalls().empty());
    EXPECT_STATUS(DoSyncWrite(client(), write2_data), ZX_ERR_SHOULD_WAIT);

    // Draining write1's orphan must trigger the latched ClearEndpointHalt(kBulkOutAddr).
    CompleteRequest(kBulkOutAddr, ZX_ERR_CANCELED, size_t{0});
    usb_state().WaitForControlOutCalls(1);
    std::vector<FakeUsbState::ControlOutCall> calls = usb_state().TakeControlOutCalls();
    ASSERT_EQ(calls.size(), 1u);
    EXPECT_EQ(calls[0].request, fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature));
    EXPECT_EQ(calls[0].index, kBulkOutAddr);

    VerifyFullWritePoolHealthy();
  }
}

TEST_F(FtdiDeviceTest, BulkOutFailedClearHaltFailsSubsequentWritesWithBadState) {
  auto async_client = ConnectAsyncSerialClient();
  usb_state().SetControlOutStatus(fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature),
                                  ZX_ERR_IO);

  std::vector<uint8_t> write_data = MakePattern(2 * kUsbBufSize, 0x22, 1);
  AsyncSerialClient::PendingWrite stalled_write;
  async_client.StartWrite(write_data, stalled_write);
  bulk_out()->WaitForPendingRequests(2);

  CompleteRequest(kBulkOutAddr, ZX_ERR_IO_REFUSED, size_t{0});
  stalled_write.done.Wait();
  EXPECT_STATUS(stalled_write.status, ZX_ERR_IO_REFUSED);
  usb_state().WaitForControlOutCalls(1);

  usb_state().SetControlOutStatus(fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature),
                                  ZX_OK);
  EXPECT_STATUS(DoSyncWrite(client(), write_data), ZX_ERR_BAD_STATE);
}

TEST_F(FtdiDeviceTest, WriteCompletesWhenMalformedArrivesAcrossSeparateBatchesOrAfterCancelAll) {
  auto async_client = ConnectAsyncSerialClient();

  // 1. Malformed completion arriving in a separate batch after an earlier valid error.
  {
    std::vector<uint8_t> write_data = MakePattern(2 * kUsbBufSize, 0x55, 1);
    AsyncSerialClient::PendingWrite write;
    async_client.StartWrite(write_data, write);
    bulk_out()->WaitForPendingRequests(2);

    bulk_out()->set_defer_cancel_completions(true);
    CompleteRequest(kBulkOutAddr, ZX_ERR_IO_REFUSED, size_t{0});
    bulk_out()->WaitForCancelAll(1);
    async_client.SyncBarrierGetInfo();
    EXPECT_FALSE(write.done.signaled());

    driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment& env) {
      env.usb_fidl().fake_endpoint(kBulkOutAddr).SendCompletionWithoutRequest(ZX_OK, 64);
    });
    write.done.Wait();
    EXPECT_STATUS(write.status, ZX_ERR_IO_REFUSED);

    driver_test().RunInDriverContext([](FtdiDevice&) {});
    const size_t wc_before = WriteCompleteCount();
    driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment& env) {
      env.usb_fidl().fake_endpoint(kBulkOutAddr).FlushDeferredCancelCompletions();
    });
    WaitForWriteCompleteCount(wc_before + 1);
    bulk_out()->set_defer_cancel_completions(false);
    VerifyFullWritePoolHealthy();
  }

  // 2. Malformed completion arriving after CancelAll() already set write_context_->status.
  {
    const size_t cancels_before = bulk_out()->CancelAllCount();
    std::vector<uint8_t> write_data = MakePattern(64, 0x66, 1);
    AsyncSerialClient::PendingWrite write;
    AsyncSerialClient::PendingCancel cancel;
    async_client.StartWrite(write_data, write);
    bulk_out()->WaitForPendingRequests(1);

    bulk_out()->set_defer_cancel_completions(true);
    async_client.StartCancelAllAndSync(cancel);
    bulk_out()->WaitForCancelAll(cancels_before + 1);
    async_client.SyncBarrierGetInfo();
    EXPECT_FALSE(write.done.signaled());
    EXPECT_FALSE(cancel.done.signaled());

    driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment& env) {
      env.usb_fidl().fake_endpoint(kBulkOutAddr).SendCompletionWithoutRequest(ZX_OK, 64);
    });
    write.done.Wait();
    cancel.done.Wait();
    EXPECT_STATUS(write.status, ZX_ERR_CANCELED);
    EXPECT_OK(cancel.status);

    driver_test().RunInDriverContext([](FtdiDevice&) {});
    const size_t wc_before = WriteCompleteCount();
    driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment& env) {
      env.usb_fidl().fake_endpoint(kBulkOutAddr).FlushDeferredCancelCompletions();
    });
    WaitForWriteCompleteCount(wc_before + 1);
    bulk_out()->set_defer_cancel_completions(false);
    VerifyFullWritePoolHealthy();
  }

  // 3. ZX_ERR_IO_REFUSED paired with a dequeued malformed completion still clears bulk-OUT halt
  //    instead of wedging subsequent writes with un-drainable stale VMO IDs.
  {
    usb_state().TakeControlOutCalls();
    std::vector<uint8_t> write_data = MakePattern(2 * kUsbBufSize, 0x77, 1);
    AsyncSerialClient::PendingWrite write;
    async_client.StartWrite(write_data, write);
    bulk_out()->WaitForPendingRequests(2);

    driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment& env) {
      env.usb_fidl()
          .fake_endpoint(kBulkOutAddr)
          .CompleteBatch({
              BatchCompletionSpec{.status = ZX_ERR_IO_REFUSED, .actual_or_data = size_t{0}},
              BatchCompletionSpec{
                  .status = ZX_OK,
                  .actual_or_data = size_t{0},
                  .clear_request_data = true,
              },
          });
    });
    write.done.Wait();
    EXPECT_STATUS(write.status, ZX_ERR_IO_REFUSED);
    EXPECT_EQ(usb_state().TakeControlOutCalls().size(), 1u);

    std::vector<uint8_t> retry_data = {0xAA, 0xBB};
    AsyncSerialClient::PendingWrite retry_write;
    async_client.StartWrite(retry_data, retry_write);
    bulk_out()->WaitForPendingRequests(1);
    CompleteRequest(kBulkOutAddr, ZX_OK, retry_data.size());
    retry_write.done.Wait();
    EXPECT_OK(retry_write.status);
  }

  // 4. Requestless/malformed completion carrying ZX_ERR_IO_REFUSED still triggers
  // ClearBulkOutHalt()
  //    while failing the active write with ZX_ERR_INTERNAL.
  {
    usb_state().TakeControlOutCalls();
    std::vector<uint8_t> write_data = MakePattern(64, 0x88, 1);
    AsyncSerialClient::PendingWrite write;
    async_client.StartWrite(write_data, write);
    bulk_out()->WaitForPendingRequests(1);

    CompleteBatch(kBulkOutAddr, {BatchCompletionSpec{
                                    .status = ZX_ERR_IO_REFUSED,
                                    .actual_or_data = size_t{0},
                                    .clear_request_data = true,
                                }});
    usb_state().WaitForControlOutCalls(1);
    write.done.Wait();
    EXPECT_STATUS(write.status, ZX_ERR_INTERNAL);
  }
}

TEST_F(FtdiDeviceTest, CancelAllWithStaleOutClearHaltRunsOnceAfterQueuedCompletionsDrain) {
  auto async_client = ConnectAsyncSerialClient();
  std::vector<uint8_t> write_data = MakePattern(2 * kUsbBufSize, 0x99, 1);
  bulk_out()->set_cancel_all_error(ZX_ERR_IO, /*clear_requests=*/false);

  AsyncSerialClient::PendingWrite stalled_write;
  async_client.StartWrite(write_data, stalled_write);
  bulk_out()->WaitForPendingRequests(2);
  CompleteRequest(kBulkOutAddr, ZX_ERR_IO_REFUSED, size_t{0});
  bulk_out()->WaitForCancelAll(1);
  stalled_write.done.Wait();
  EXPECT_STATUS(stalled_write.status, ZX_ERR_IO_REFUSED);

  // CancelAll() succeeds and queues the orphaned request's ZX_ERR_IO_REFUSED OnCompletion event.
  // ClearEndpointHalt(kBulkOutAddr) must run only once after WriteComplete() drains that event,
  // without leaking saw_io_refused onto subsequent writes.
  bulk_out()->set_cancel_all_error(std::nullopt);
  bulk_out()->SetNextCancelStatus(ZX_ERR_IO_REFUSED, 0);
  usb_state().TakeControlOutCalls();
  driver_test().RunInDriverContext([](FtdiDevice&) {});
  const size_t wc_before = WriteCompleteCount();
  AsyncSerialClient::PendingCancel cancel;
  async_client.StartCancelAllAndSync(cancel);
  cancel.done.Wait();
  EXPECT_OK(cancel.status);
  WaitForWriteCompleteCount(wc_before + 1);
  usb_state().WaitForControlOutCalls(1);
  EXPECT_EQ(usb_state().TakeControlOutCalls().size(), 1u);

  std::vector<uint8_t> clean_data = MakePattern(32, 0x12, 1);
  AsyncSerialClient::PendingWrite clean_write;
  async_client.StartWrite(clean_data, clean_write);
  bulk_out()->WaitForPendingRequests(1);
  CompleteRequest(kBulkOutAddr, ZX_OK, clean_data.size());
  clean_write.done.Wait();
  EXPECT_OK(clean_write.status);
  EXPECT_TRUE(usb_state().TakeControlOutCalls().empty());
}

TEST_F(FtdiDeviceTest, WriteStaleOverlapReconcilesMalformedCompletionOnActiveWriteExit) {
  auto async_client = ConnectAsyncSerialClient();
  usb_state().TakeControlOutCalls();

  // Abandon Write #1 without IO_REFUSED so V1 stays in stale_out_vmo_ids_ with
  // pending_bulk_out_halt_clear_ == false.
  std::vector<uint8_t> write1_data = MakePattern(64, 0x11, 1);
  AsyncSerialClient::PendingWrite write1;
  AsyncSerialClient::PendingCancel cancel1;
  async_client.StartWrite(write1_data, write1);
  bulk_out()->WaitForPendingRequests(1);
  bulk_out()->set_cancel_all_error(ZX_ERR_IO_NOT_PRESENT, /*clear_requests=*/false);
  async_client.StartCancelAllAndSync(cancel1);
  write1.done.Wait();
  cancel1.done.Wait();
  EXPECT_STATUS(write1.status, ZX_ERR_CANCELED);
  EXPECT_OK(cancel1.status);
  bulk_out()->set_cancel_all_error(std::nullopt);

  // Start Write #2 (V2, V3) while V1 is still pending in bulk_out.
  std::vector<uint8_t> write2_data = MakePattern(2 * kUsbBufSize, 0x22, 1);
  AsyncSerialClient::PendingWrite write2;
  async_client.StartWrite(write2_data, write2);
  bulk_out()->WaitForPendingRequests(3);

  // Defer CancelAll completions, then complete V3 with ZX_ERR_IO_REFUSED followed by an
  // unidentifiable malformed completion while V1 and V2 are still deferred on the endpoint.
  // Reconciling Write #2's uncompleted V2 with the malformed count must keep Write() gated until
  // V1 and V2 drain, then clear bulk-OUT halt cleanly.
  bulk_out()->set_defer_cancel_completions(true);
  driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment& env) {
    env.usb_fidl().fake_endpoint(kBulkOutAddr).CompleteBackRequest(ZX_ERR_IO_REFUSED, 0);
    env.usb_fidl().fake_endpoint(kBulkOutAddr).SendCompletionWithoutRequest(ZX_OK, 64);
  });
  write2.done.Wait();
  EXPECT_STATUS(write2.status, ZX_ERR_IO_REFUSED);
  EXPECT_EQ(bulk_out()->DeferredCancelCompletionCount(), 2u);
  EXPECT_STATUS(DoSyncWrite(client(), write1_data), ZX_ERR_SHOULD_WAIT);

  driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment& env) {
    env.usb_fidl().fake_endpoint(kBulkOutAddr).FlushDeferredCancelCompletions();
  });
  usb_state().WaitForControlOutCalls(1);
  bulk_out()->set_defer_cancel_completions(false);
  std::vector<FakeUsbState::ControlOutCall> calls = usb_state().TakeControlOutCalls();
  ASSERT_EQ(calls.size(), 1u);
  EXPECT_EQ(calls[0].request, fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature));
  EXPECT_EQ(calls[0].index, kBulkOutAddr);

  AsyncSerialClient::PendingWrite recovery_write;
  async_client.StartWrite(write1_data, recovery_write);
  bulk_out()->WaitForPendingRequests(1);
  CompleteRequest(kBulkOutAddr, ZX_OK, write1_data.size());
  recovery_write.done.Wait();
  EXPECT_OK(recovery_write.status);
}

TEST(FtdiDeviceLifecycleTest, StopCancelsAndClosesEndpointsAndAbortsPendingOps) {
  // Sub-case 1: Stop() while Read is parked, Write is in flight, and CancelAll is deferred.
  {
    SCOPED_TRACE("Stop with parked Read, pending Write, and deferred CancelAll");
    fdf_testing::BackgroundDriverTest<FixtureConfig> driver_test;
    fdf::UnownedSynchronizedDispatcher client_dispatcher =
        driver_test.runtime().StartBackgroundDispatcher();
    std::shared_ptr<FakeUsbState> usb_state =
        driver_test.RunInEnvironmentTypeContext<std::shared_ptr<FakeUsbState>>(
            [](FtdiTestEnvironment& env) { return env.fake_usb().state(); });
    ASSERT_OK(driver_test.StartDriver().status_value());

    CustomFakeEndpoint* bulk_in = GetFakeEndpoint(driver_test, kBulkInAddr);
    CustomFakeEndpoint* bulk_out = GetFakeEndpoint(driver_test, kBulkOutAddr);
    bulk_in->WaitForPendingRequests(kReadReqCount);
    bulk_out->set_defer_cancel_completions(true);

    std::vector<uint8_t> write_data = MakePattern(kUsbBufSize, 0x10, 1);
    std::vector<std::string> completion_order;
    AsyncSerialClient::PendingWrite write;
    AsyncSerialClient::PendingCancel cancel;
    AsyncSerialClient::PendingRead read;

    zx::result client_end = driver_test.Connect<fuchsia_hardware_serialimpl::Service::Device>(
        FtdiDevice::kSerialChildName);
    ASSERT_OK(client_end.status_value());
    AsyncSerialClient async_client(client_dispatcher->get(), *std::move(client_end));

    // Queue a Write, issue CancelAll (deferred on bulk OUT), wait for bulk IN's CancelAll re-arms
    // to settle, then park a Read so Read, Write, and CancelAll are all pending during Stop().
    async_client.StartWrite(write_data, write, &completion_order, "write");
    bulk_out->WaitForPendingRequests(1);

    async_client.StartCancelAllAndSync(cancel, &completion_order, "cancel_all");
    bulk_out->WaitForCancelAll(1);
    bulk_in->WaitForTotalQueued(2 * kReadReqCount);
    bulk_in->WaitForPendingRequests(kReadReqCount);

    async_client.StartReadAndSync(read, &completion_order, "read");
    EXPECT_FALSE(read.done.signaled());
    EXPECT_FALSE(write.done.signaled());
    EXPECT_FALSE(cancel.done.signaled());

    // On this synchronous non-I2C Stop() path, FinishStop() calls EndpointClient::Close(), which
    // deactivates EventHandler synchronously so ReadComplete is not invoked for this completion
    // and no requests are re-queued during Stop().
    bulk_in->SetNextCancelStatus(ZX_OK, kFtdiStatusSize + 2);
    const size_t in_queued_before_stop = bulk_in->TotalQueuedCount();

    ASSERT_OK(driver_test.StopDriver().status_value());
    read.done.Wait();
    write.done.Wait();
    cancel.done.Wait();

    EXPECT_STATUS(read.result.status_value(), ZX_ERR_CANCELED);
    EXPECT_STATUS(write.status, ZX_ERR_CANCELED);
    EXPECT_OK(cancel.status);
    EXPECT_EQ(completion_order, (std::vector<std::string>{"read", "write", "cancel_all"}));
    EXPECT_EQ(bulk_in->CancelAllCount(), 2u);
    EXPECT_EQ(bulk_out->CancelAllCount(), 2u);
    EXPECT_EQ(bulk_in->TotalQueuedCount(), in_queued_before_stop);
    EXPECT_EQ(bulk_in->pending_request_count(), 0u);
    EXPECT_EQ(bulk_out->pending_request_count(), 0u);
    bulk_in->WaitForUnbind();
    bulk_out->WaitForUnbind();
    AssertZeroBanjoDataPathCalls(*usb_state);
  }

  // Sub-case 2: Stop() while completed reads (including a partially consumed entry) are buffered
  // and a Write is pending.
  {
    SCOPED_TRACE("Stop with buffered completed reads and pending Write");
    fdf_testing::BackgroundDriverTest<FixtureConfig> driver_test;
    fdf::UnownedSynchronizedDispatcher client_dispatcher =
        driver_test.runtime().StartBackgroundDispatcher();
    std::shared_ptr<FakeUsbState> usb_state =
        driver_test.RunInEnvironmentTypeContext<std::shared_ptr<FakeUsbState>>(
            [](FtdiTestEnvironment& env) { return env.fake_usb().state(); });
    ASSERT_OK(driver_test.StartDriver().status_value());

    CustomFakeEndpoint* bulk_in = GetFakeEndpoint(driver_test, kBulkInAddr);
    CustomFakeEndpoint* bulk_out = GetFakeEndpoint(driver_test, kBulkOutAddr);
    bulk_in->WaitForPendingRequests(kReadReqCount);

    zx::result sync_client_end = driver_test.Connect<fuchsia_hardware_serialimpl::Service::Device>(
        FtdiDevice::kSerialChildName);
    ASSERT_OK(sync_client_end.status_value());
    fdf::WireSyncClient<fuchsia_hardware_serialimpl::Device> sync_client(
        *std::move(sync_client_end));

    std::vector<uint8_t> write_data = MakePattern(2 * kUsbBufSize, 0x25, 1);
    AsyncSerialClient::PendingRead probe_read;
    AsyncSerialClient::PendingWrite write;
    zx::result async_client_end = driver_test.Connect<fuchsia_hardware_serialimpl::Service::Device>(
        FtdiDevice::kSerialChildName);
    ASSERT_OK(async_client_end.status_value());
    AsyncSerialClient async_client(client_dispatcher->get(), *std::move(async_client_end));

    // Buffer 5 full packets (exceeding kMaxBuf) behind a probe Read() in a single batch.
    async_client.StartReadAndSync(probe_read);
    constexpr size_t kMaxPayload = kUsbBufSize - kFtdiStatusSize;
    std::vector<BatchCompletionSpec> batch;
    batch.push_back(BatchCompletionSpec{
        .status = ZX_OK,
        .actual_or_data = MakeFtdiPacket(std::vector<uint8_t>{0x01}),
    });
    for (size_t i = 0; i < 5; ++i) {
      batch.push_back(BatchCompletionSpec{
          .status = ZX_OK,
          .actual_or_data = MakeFtdiPacket(MakePattern(kMaxPayload, 0x10, 1)),
      });
    }
    driver_test.RunInEnvironmentTypeContext([&](FtdiTestEnvironment& env) {
      env.usb_fidl().fake_endpoint(kBulkInAddr).CompleteBatch(std::move(batch));
    });
    probe_read.done.Wait();
    ASSERT_OK(probe_read.result.status_value());

    // Consume kMaxBuf bytes so the 5th buffered entry has read_offset_ > 0.
    zx::result<std::vector<uint8_t>> partial_read = DoSyncRead(sync_client);
    ASSERT_OK(partial_read.status_value());
    EXPECT_EQ(partial_read->size(), fuchsia_io::wire::kMaxBuf);
    bulk_in->WaitForTotalQueued(kReadReqCount + 5);

    async_client.StartWrite(write_data, write);
    bulk_out->WaitForPendingRequests(2);

    const size_t in_queued_before_stop = bulk_in->TotalQueuedCount();
    ASSERT_OK(driver_test.StopDriver().status_value());
    write.done.Wait();

    EXPECT_STATUS(write.status, ZX_ERR_CANCELED);
    EXPECT_EQ(bulk_in->CancelAllCount(), 1u);
    EXPECT_EQ(bulk_out->CancelAllCount(), 1u);
    EXPECT_EQ(bulk_in->TotalQueuedCount(), in_queued_before_stop);
    EXPECT_EQ(bulk_in->pending_request_count(), 0u);
    EXPECT_EQ(bulk_out->pending_request_count(), 0u);
    bulk_in->WaitForUnbind();
    bulk_out->WaitForUnbind();
    AssertZeroBanjoDataPathCalls(*usb_state);
  }
}

TEST(FtdiDeviceLifecycleTest, UnexpectedEndpointUnbindFailsPendingOpsAndRejectsSubsequentOps) {
  constexpr std::array<std::pair<const char*, uint8_t>, 2> kEndpoints = {
      std::pair<const char*, uint8_t>{"bulk IN", kBulkInAddr},
      std::pair<const char*, uint8_t>{"bulk OUT", kBulkOutAddr},
  };

  for (const auto& [name, ep_addr] : kEndpoints) {
    // Sub-case 1: Unbind while Read() and Write() are pending fails both with ZX_ERR_IO_NOT_PRESENT
    // and rejects subsequent Read()/Write()/Config() with ZX_ERR_IO_NOT_PRESENT.
    {
      SCOPED_TRACE(std::string(name) + " (Read + Write)");
      fdf_testing::BackgroundDriverTest<FixtureConfig> driver_test;
      fdf::UnownedSynchronizedDispatcher client_dispatcher =
          driver_test.runtime().StartBackgroundDispatcher();
      std::shared_ptr<FakeUsbState> usb_state =
          driver_test.RunInEnvironmentTypeContext<std::shared_ptr<FakeUsbState>>(
              [](FtdiTestEnvironment& env) { return env.fake_usb().state(); });
      ASSERT_OK(driver_test.StartDriver().status_value());

      CustomFakeEndpoint* bulk_in = GetFakeEndpoint(driver_test, kBulkInAddr);
      CustomFakeEndpoint* bulk_out = GetFakeEndpoint(driver_test, kBulkOutAddr);
      bulk_in->WaitForPendingRequests(kReadReqCount);

      zx::result sync_client_end =
          driver_test.Connect<fuchsia_hardware_serialimpl::Service::Device>(
              FtdiDevice::kSerialChildName);
      ASSERT_OK(sync_client_end.status_value());
      fdf::WireSyncClient<fuchsia_hardware_serialimpl::Device> sync_client(
          *std::move(sync_client_end));

      std::vector<uint8_t> write_data = MakePattern(kUsbBufSize, 0x61, 1);
      AsyncSerialClient::PendingRead read1;
      AsyncSerialClient::PendingWrite write1;
      zx::result async_client_end =
          driver_test.Connect<fuchsia_hardware_serialimpl::Service::Device>(
              FtdiDevice::kSerialChildName);
      ASSERT_OK(async_client_end.status_value());
      AsyncSerialClient async_client(client_dispatcher->get(), *std::move(async_client_end));

      async_client.StartReadAndSync(read1);
      async_client.StartWrite(write_data, write1);
      bulk_out->WaitForPendingRequests(1);

      driver_test.RunInEnvironmentTypeContext([ep_addr](FtdiTestEnvironment& env) {
        env.usb_fidl().fake_endpoint(ep_addr).Disconnect();
      });

      read1.done.Wait();
      write1.done.Wait();
      EXPECT_STATUS(read1.result.status_value(), ZX_ERR_IO_NOT_PRESENT);
      EXPECT_STATUS(write1.status, ZX_ERR_IO_NOT_PRESENT);

      // Subsequent Read(), Write(), and Config() must fail immediately with ZX_ERR_IO_NOT_PRESENT,
      // and CancelAll() must complete cleanly without hanging.
      EXPECT_STATUS(DoSyncRead(sync_client).status_value(), ZX_ERR_IO_NOT_PRESENT);
      std::vector<uint8_t> write2_data = {0x01, 0x02};
      EXPECT_STATUS(DoSyncWrite(sync_client, write2_data), ZX_ERR_IO_NOT_PRESENT);
      EXPECT_STATUS(DoSyncConfig(sync_client, 9600), ZX_ERR_IO_NOT_PRESENT);
      {
        fdf::Arena arena('TEST');
        EXPECT_OK(sync_client.buffer(arena)->CancelAll().status());
      }

      ASSERT_OK(driver_test.StopDriver().status_value());
      AssertZeroBanjoDataPathCalls(*usb_state);
    }

    // Sub-case 2: Unbind while Read(), Write(), and deferred CancelAll() are all pending.
    {
      SCOPED_TRACE(std::string(name) + " (Read + Write + deferred CancelAll)");
      fdf_testing::BackgroundDriverTest<FixtureConfig> driver_test;
      fdf::UnownedSynchronizedDispatcher client_dispatcher =
          driver_test.runtime().StartBackgroundDispatcher();
      std::shared_ptr<FakeUsbState> usb_state =
          driver_test.RunInEnvironmentTypeContext<std::shared_ptr<FakeUsbState>>(
              [](FtdiTestEnvironment& env) { return env.fake_usb().state(); });
      ASSERT_OK(driver_test.StartDriver().status_value());

      CustomFakeEndpoint* bulk_in = GetFakeEndpoint(driver_test, kBulkInAddr);
      CustomFakeEndpoint* bulk_out = GetFakeEndpoint(driver_test, kBulkOutAddr);
      bulk_in->WaitForPendingRequests(kReadReqCount);
      bulk_out->set_defer_cancel_completions(true);

      std::vector<uint8_t> write_data = MakePattern(kUsbBufSize, 0x71, 1);
      AsyncSerialClient::PendingWrite write1;
      AsyncSerialClient::PendingCancel cancel1;
      AsyncSerialClient::PendingRead read1;
      zx::result async_client_end =
          driver_test.Connect<fuchsia_hardware_serialimpl::Service::Device>(
              FtdiDevice::kSerialChildName);
      ASSERT_OK(async_client_end.status_value());
      AsyncSerialClient async_client(client_dispatcher->get(), *std::move(async_client_end));

      async_client.StartWrite(write_data, write1);
      bulk_out->WaitForPendingRequests(1);

      async_client.StartCancelAllAndSync(cancel1);
      bulk_out->WaitForCancelAll(1);
      bulk_in->WaitForTotalQueued(2 * kReadReqCount);
      async_client.StartReadAndSync(read1);

      driver_test.RunInEnvironmentTypeContext([ep_addr](FtdiTestEnvironment& env) {
        env.usb_fidl().fake_endpoint(ep_addr).Disconnect();
      });

      read1.done.Wait();
      write1.done.Wait();
      cancel1.done.Wait();
      EXPECT_STATUS(read1.result.status_value(), ZX_ERR_IO_NOT_PRESENT);
      EXPECT_STATUS(write1.status, ZX_ERR_CANCELED);
      EXPECT_OK(cancel1.status);

      ASSERT_OK(driver_test.StopDriver().status_value());
      AssertZeroBanjoDataPathCalls(*usb_state);
    }
  }
}

TEST(FtdiDeviceLifecycleTest, UnexpectedEndpointUnbindWakesBlockedFtdiSerialReadAndCreateI2C) {
  constexpr std::array<std::pair<const char*, uint8_t>, 2> kEndpoints = {
      std::pair<const char*, uint8_t>{"bulk IN", kBulkInAddr},
      std::pair<const char*, uint8_t>{"bulk OUT", kBulkOutAddr},
  };

  for (const auto& [name, ep_addr] : kEndpoints) {
    // Sub-case 1: Direct FtdiSerial::Read() blocked waiting for the 2nd byte wakes immediately
    // with ZX_ERR_IO_NOT_PRESENT (NOT ZX_ERR_TIMED_OUT) on unexpected endpoint unbind.
    {
      SCOPED_TRACE(std::string(name) + " (FtdiSerial::Read)");
      fdf_testing::BackgroundDriverTest<FixtureConfig> driver_test;
      std::shared_ptr<FakeUsbState> usb_state =
          driver_test.RunInEnvironmentTypeContext<std::shared_ptr<FakeUsbState>>(
              [](FtdiTestEnvironment& env) { return env.fake_usb().state(); });
      ASSERT_OK(driver_test.StartDriver().status_value());

      CustomFakeEndpoint* bulk_in = GetFakeEndpoint(driver_test, kBulkInAddr);
      bulk_in->WaitForPendingRequests(kReadReqCount);

      FtdiDevice* device = nullptr;
      FtdiSerial* serial = nullptr;
      driver_test.RunInDriverContext([&](FtdiDevice& dev) {
        device = &dev;
        serial = &dev;
      });
      ASSERT_NE(device, nullptr);
      ASSERT_NE(serial, nullptr);

      libsync::Completion read_waiting;
      device->SetSerialReadHooksForTesting([&] { read_waiting.Signal(); }, nullptr);
      zx_status_t read_status = ZX_ERR_INTERNAL;
      std::thread reader([&] {
        uint8_t buf[2] = {};
        read_status = serial->Read(buf, sizeof(buf));
        read_waiting.Signal();
      });

      // Deliver 1 byte so FtdiSerial::Read(buf, 2) consumes it, re-queues the bulk-IN request
      // (proving it entered the read loop), and blocks on serial_readable_ for the 2nd byte.
      driver_test.RunInEnvironmentTypeContext([](FtdiTestEnvironment& env) {
        env.usb_fidl()
            .fake_endpoint(kBulkInAddr)
            .RequestComplete(ZX_OK, MakeFtdiPacket(std::vector<uint8_t>{0xFA}));
      });
      bulk_in->WaitForTotalQueued(kReadReqCount + 1);
      read_waiting.Wait();
      device->SetSerialReadHooksForTesting({}, {});

      driver_test.RunInEnvironmentTypeContext([ep_addr](FtdiTestEnvironment& env) {
        env.usb_fidl().fake_endpoint(ep_addr).Disconnect();
      });

      reader.join();
      EXPECT_STATUS(read_status, ZX_ERR_IO_NOT_PRESENT);

      ASSERT_OK(driver_test.StopDriver().status_value());
      AssertZeroBanjoDataPathCalls(*usb_state);
    }

    // Sub-case 2: CreateI2C / Mpsse::Sync() blocked in FtdiSerial::Read() wakes immediately on
    // unexpected endpoint unbind without publishing "ftdi-i2c".
    {
      SCOPED_TRACE(std::string(name) + " (CreateI2C Mpsse::Sync)");
      fdf_testing::BackgroundDriverTest<FixtureConfig> driver_test;
      std::shared_ptr<FakeUsbState> usb_state =
          driver_test.RunInEnvironmentTypeContext<std::shared_ptr<FakeUsbState>>(
              [](FtdiTestEnvironment& env) { return env.fake_usb().state(); });
      ASSERT_OK(driver_test.StartDriver().status_value());

      CustomFakeEndpoint* bulk_in = GetFakeEndpoint(driver_test, kBulkInAddr);
      CustomFakeEndpoint* bulk_out = GetFakeEndpoint(driver_test, kBulkOutAddr);
      bulk_in->WaitForPendingRequests(kReadReqCount);

      zx::result ftdi_client_end = driver_test.ConnectThroughDevfs<fuchsia_hardware_ftdi::Device>(
          FtdiDevice::kSerialChildName);
      ASSERT_OK(ftdi_client_end.status_value());
      fidl::WireSyncClient<fuchsia_hardware_ftdi::Device> ftdi_client(std::move(*ftdi_client_end));

      libsync::Completion read_waiting;
      libsync::Completion read_exited;
      zx_status_t read_status = ZX_ERR_INTERNAL;
      FtdiDevice* device = nullptr;
      driver_test.RunInDriverContext([&](FtdiDevice& dev) {
        device = &dev;
        dev.SetSerialReadHooksForTesting([&] { read_waiting.Signal(); },
                                         [&](zx_status_t status) {
                                           read_status = status;
                                           read_waiting.Signal();
                                           read_exited.Signal();
                                         });
      });
      ASSERT_NE(device, nullptr);

      fuchsia_hardware_ftdi::wire::I2cBusLayout layout{.scl = 0, .sda_out = 1, .sda_in = 2};
      fuchsia_hardware_ftdi::wire::I2cDevice i2c_dev{.address = 0x3c};
      ASSERT_OK(ftdi_client->CreateI2C(layout, i2c_dev).status());

      // Complete Mpsse::Sync()'s 0xAB write, then send 1 of 2 sync bytes so Mpsse::Sync() is
      // deterministically blocked inside FtdiSerial::Read(buf, 2).
      bulk_out->WaitForPendingRequests(1);
      driver_test.RunInEnvironmentTypeContext([](FtdiTestEnvironment& env) {
        env.usb_fidl().fake_endpoint(kBulkOutAddr).RequestComplete(ZX_OK, size_t{1});
        env.usb_fidl()
            .fake_endpoint(kBulkInAddr)
            .RequestComplete(ZX_OK, MakeFtdiPacket(std::vector<uint8_t>{0xFA}));
      });
      bulk_in->WaitForTotalQueued(kReadReqCount + 1);
      read_waiting.Wait();

      driver_test.RunInEnvironmentTypeContext([ep_addr](FtdiTestEnvironment& env) {
        env.usb_fidl().fake_endpoint(ep_addr).Disconnect();
      });
      read_exited.Wait();
      EXPECT_STATUS(read_status, ZX_ERR_IO_NOT_PRESENT);

      // Synchronize on i2c_dispatcher_: GetMaxTransferSize() can only run once Enable() has exited
      // FtdiSerial::Read() and posted on_enable_complete.
      zx::result i2c_client_end =
          driver_test.Connect<fuchsia_hardware_i2cimpl::Service::Device>(FtdiDevice::kI2cChildName);
      ASSERT_OK(i2c_client_end.status_value());
      fdf::WireSyncClient<fuchsia_hardware_i2cimpl::Device> i2c_client(*std::move(i2c_client_end));
      {
        fdf::Arena arena('TEST');
        auto max_size = i2c_client.buffer(arena)->GetMaxTransferSize();
        ASSERT_OK(max_size.status());
        ASSERT_TRUE(max_size->is_ok());
      }
      driver_test.RunInDriverContext([](FtdiDevice&) {});

      bool has_i2c_child = driver_test.RunInNodeContext<bool>([](fdf_testing::TestNode& node) {
        return node.children().contains(FtdiDevice::kI2cChildName);
      });
      EXPECT_FALSE(has_i2c_child);

      ASSERT_OK(driver_test.StopDriver().status_value());
      AssertZeroBanjoDataPathCalls(*usb_state);
    }
  }
}

class FtdiDeviceStartFailureTest : public ::testing::Test {
 protected:
  void SetUp() override {
    usb_state_ = driver_test_.RunInEnvironmentTypeContext<std::shared_ptr<FakeUsbState>>(
        [](FtdiTestEnvironment& env) { return env.fake_usb().state(); });
  }

  void TearDown() override { AssertZeroBanjoDataPathCalls(*usb_state_); }

  fdf_testing::BackgroundDriverTest<FixtureConfig>& driver_test() { return driver_test_; }
  FakeUsbState& usb_state() { return *usb_state_; }

 private:
  fdf_testing::BackgroundDriverTest<FixtureConfig> driver_test_;
  std::shared_ptr<FakeUsbState> usb_state_;
};

TEST_F(FtdiDeviceStartFailureTest, StartFailureMissingUsbProtocol) {
  driver_test().RunInEnvironmentTypeContext(
      [](FtdiTestEnvironment& env) { env.set_serve_usb_protocol(false); });
  zx::result<> start = driver_test().StartDriver();
  EXPECT_STATUS(start.status_value(), ZX_ERR_NOT_FOUND);
}

TEST_F(FtdiDeviceStartFailureTest, StartFailureMissingUsbService) {
  driver_test().RunInEnvironmentTypeContext(
      [](FtdiTestEnvironment& env) { env.set_serve_usb_service(false); });
  zx::result<> start = driver_test().StartDriver();
  EXPECT_STATUS(start.status_value(), ZX_ERR_PEER_CLOSED);
}

TEST_F(FtdiDeviceStartFailureTest, StartFailureMissingEndpoints) {
  usb_state().SetDescriptors(MakeDescriptors(0, true, false));
  zx::result<> start = driver_test().StartDriver();
  EXPECT_STATUS(start.status_value(), ZX_ERR_NOT_SUPPORTED);
}

TEST_F(FtdiDeviceStartFailureTest, StartFailureInterfaceNumberOutOfRange) {
  usb_state().SetDescriptors(MakeDescriptors(4, true, true));
  zx::result<> start = driver_test().StartDriver();
  EXPECT_STATUS(start.status_value(), ZX_ERR_NOT_SUPPORTED);
}

TEST_F(FtdiDeviceStartFailureTest, StartFailureResetFails) {
  usb_state().SetControlOutStatus(kFtdiSioResetRequest, ZX_ERR_IO);
  zx::result<> start = driver_test().StartDriver();
  EXPECT_STATUS(start.status_value(), ZX_ERR_IO);
}

TEST_F(FtdiDeviceStartFailureTest, StartFailureSetBaudrateFails) {
  usb_state().SetControlOutStatus(kFtdiSioSetBaudrate, ZX_ERR_IO_REFUSED);
  zx::result<> start = driver_test().StartDriver();
  EXPECT_STATUS(start.status_value(), ZX_ERR_IO_REFUSED);
}

TEST_F(FtdiDeviceStartFailureTest, StartFailureBulkInConnectFails) {
  driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment& env) {
    env.usb_fidl().set_connect_error(kBulkInAddr, ZX_ERR_NO_RESOURCES);
  });

  zx::result<> start = driver_test().StartDriver();
  // EndpointClient::Init maps ConnectToEndpoint FIDL domain errors to ZX_ERR_INTERNAL.
  EXPECT_STATUS(start.status_value(), ZX_ERR_INTERNAL);

  CustomFakeEndpoint* bulk_in = GetFakeEndpoint(driver_test(), kBulkInAddr);
  CustomFakeEndpoint* bulk_out = GetFakeEndpoint(driver_test(), kBulkOutAddr);
  EXPECT_EQ(bulk_in->ConnectCount(), 0u);
  EXPECT_EQ(bulk_in->CancelAllCount(), 0u);
  EXPECT_EQ(bulk_out->ConnectCount(), 0u);
}

TEST_F(FtdiDeviceStartFailureTest, StartFailureBulkInPartialRegisterVmos) {
  driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment& env) {
    env.usb_fidl().fake_endpoint(kBulkInAddr).set_max_registered_vmos(kReadReqCount - 1);
  });

  zx::result<> start = driver_test().StartDriver();
  EXPECT_STATUS(start.status_value(), ZX_ERR_NO_MEMORY);

  CustomFakeEndpoint* bulk_in = GetFakeEndpoint(driver_test(), kBulkInAddr);
  CustomFakeEndpoint* bulk_out = GetFakeEndpoint(driver_test(), kBulkOutAddr);
  EXPECT_EQ(bulk_in->ConnectCount(), 1u);
  EXPECT_EQ(bulk_in->RegisteredVmoCount(), kReadReqCount - 1);
  EXPECT_EQ(bulk_in->CancelAllCount(), 1u);
  EXPECT_EQ(bulk_in->TotalQueuedCount(), 0u);
  EXPECT_EQ(bulk_out->ConnectCount(), 0u);
  bulk_in->WaitForUnbind();
}

TEST_F(FtdiDeviceStartFailureTest, StartFailureBulkOutConnectFailsRollsBackBulkIn) {
  driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment& env) {
    env.usb_fidl().set_connect_error(kBulkOutAddr, ZX_ERR_NO_RESOURCES);
  });

  zx::result<> start = driver_test().StartDriver();
  EXPECT_STATUS(start.status_value(), ZX_ERR_INTERNAL);

  CustomFakeEndpoint* bulk_in = GetFakeEndpoint(driver_test(), kBulkInAddr);
  CustomFakeEndpoint* bulk_out = GetFakeEndpoint(driver_test(), kBulkOutAddr);
  EXPECT_EQ(bulk_in->ConnectCount(), 1u);
  EXPECT_EQ(bulk_in->RegisteredVmoCount(), kReadReqCount);
  EXPECT_EQ(bulk_in->CancelAllCount(), 1u);
  EXPECT_EQ(bulk_in->TotalQueuedCount(), 0u);
  EXPECT_EQ(bulk_out->ConnectCount(), 0u);
  EXPECT_EQ(bulk_out->CancelAllCount(), 0u);
  bulk_in->WaitForUnbind();
}

TEST_F(FtdiDeviceStartFailureTest, StartFailureBulkOutPartialRegisterVmosRollsBackBothEndpoints) {
  driver_test().RunInEnvironmentTypeContext([](FtdiTestEnvironment& env) {
    env.usb_fidl().fake_endpoint(kBulkOutAddr).set_max_registered_vmos(kWriteReqCount - 1);
  });

  zx::result<> start = driver_test().StartDriver();
  EXPECT_STATUS(start.status_value(), ZX_ERR_NO_MEMORY);

  CustomFakeEndpoint* bulk_in = GetFakeEndpoint(driver_test(), kBulkInAddr);
  CustomFakeEndpoint* bulk_out = GetFakeEndpoint(driver_test(), kBulkOutAddr);
  EXPECT_EQ(bulk_in->ConnectCount(), 1u);
  EXPECT_EQ(bulk_in->RegisteredVmoCount(), kReadReqCount);
  EXPECT_EQ(bulk_in->CancelAllCount(), 1u);
  EXPECT_EQ(bulk_in->TotalQueuedCount(), 0u);
  EXPECT_EQ(bulk_out->ConnectCount(), 1u);
  EXPECT_EQ(bulk_out->RegisteredVmoCount(), kWriteReqCount - 1);
  EXPECT_EQ(bulk_out->CancelAllCount(), 1u);
  EXPECT_EQ(bulk_out->TotalQueuedCount(), 0u);
  bulk_in->WaitForUnbind();
  bulk_out->WaitForUnbind();
}

}  // namespace
}  // namespace ftdi_serial
