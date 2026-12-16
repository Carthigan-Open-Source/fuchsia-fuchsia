// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "usb-cdc-acm.h"

#include <endian.h>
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
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/fdf/cpp/dispatcher.h>
#include <lib/zx/time.h>
#include <zircon/compiler.h>
#include <zircon/errors.h>
#include <zircon/types.h>

#include <algorithm>
#include <array>
#include <atomic>
#include <condition_variable>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <deque>
#include <functional>
#include <map>
#include <memory>
#include <mutex>
#include <optional>
#include <string>
#include <utility>
#include <variant>
#include <vector>

#include <gtest/gtest.h>
#include <usb/descriptors.h>

#include "src/devices/usb/lib/usb-endpoint/testing/fake-usb-endpoint-server.h"
#include "src/lib/testing/predicates/status.h"

namespace usb_cdc_acm_serial {
namespace {

namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace fendpoint = fuchsia_hardware_usb_endpoint;
namespace frequest = fuchsia_hardware_usb_request;
namespace fserial = fuchsia_hardware_serial;
namespace fserialimpl = fuchsia_hardware_serialimpl;

// Spans several write requests but fits in the first batch, so every request is queued directly
// by Write() and none is refilled from WriteComplete().
constexpr size_t kWriteSize = 2 * kUsbBufferSize + 904;
static_assert(kWriteSize > kUsbBufferSize);
static_assert(kWriteSize <= kWriteRequestCount * kUsbBufferSize);
constexpr size_t kExpectedWriteRequests = (kWriteSize + kUsbBufferSize - 1) / kUsbBufferSize;

constexpr uint8_t kCommInterfaceNum = 0;
constexpr uint8_t kDataInterfaceNum = 1;
constexpr uint8_t kBulkInAddr = fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn) | 1;
constexpr uint8_t kBulkOutAddr = fidl::ToUnderlying(fdescriptor::EndpointDirection::kOut) | 2;

struct UsbCdcAcmLineCoding {
  uint32_t dwDTERate = 0;
  uint8_t bCharFormat = 0;
  uint8_t bParityType = 0;
  uint8_t bDataBits = 0;
} __PACKED;
static_assert(sizeof(UsbCdcAcmLineCoding) == 7);

struct ControlTransfer {
  bool is_in = false;
  uint8_t request_type = 0;
  uint8_t request = 0;
  uint16_t value = 0;
  uint16_t index = 0;
  size_t length = 0;
  std::vector<uint8_t> data;
};

std::vector<uint8_t> MakePattern(size_t length, uint8_t seed = 0, uint8_t stride = 1) {
  std::vector<uint8_t> data(length);
  for (size_t i = 0; i < length; ++i) {
    data[i] = static_cast<uint8_t>(seed + (i * stride));
  }
  return data;
}

std::vector<uint8_t> EncodeLineCoding(const UsbCdcAcmLineCoding& coding) {
  const auto* bytes = reinterpret_cast<const uint8_t*>(&coding);
  return std::vector<uint8_t>(bytes, bytes + sizeof(coding));
}

// Banjo USB parent fake: serves descriptors and EP0 control transfers only.
// Legacy Banjo data-path ops (UsbRequestQueue, UsbCancelAll, UsbGetRequestSize) must never be
// called after the FIDL Endpoint migration.
class FakeUsbDevice : public ddk::UsbProtocol<FakeUsbDevice> {
 public:
  compat::DeviceServer::BanjoConfig GetBanjoConfig() {
    compat::DeviceServer::BanjoConfig config{ZX_PROTOCOL_USB};
    config.callbacks[ZX_PROTOCOL_USB] = banjo_server_.callback();
    return config;
  }

  void set_control_in_status(zx_status_t status) {
    std::lock_guard<std::mutex> lock(mutex_);
    control_in_status_ = status;
  }

  void set_control_out_status(zx_status_t status) {
    std::lock_guard<std::mutex> lock(mutex_);
    control_out_status_ = status;
  }

  void set_control_in_override_len(std::optional<size_t> len) {
    std::lock_guard<std::mutex> lock(mutex_);
    control_in_override_len_ = len;
  }

  void set_reset_endpoint_status(zx_status_t status) {
    std::lock_guard<std::mutex> lock(mutex_);
    reset_endpoint_status_ = status;
  }

  std::vector<uint8_t> TakeResetEndpointCalls() {
    std::lock_guard<std::mutex> lock(mutex_);
    return std::exchange(reset_endpoint_calls_, {});
  }

  std::vector<ControlTransfer> TakeControlTransfers() {
    std::lock_guard<std::mutex> lock(mutex_);
    return std::exchange(control_transfers_, {});
  }

  size_t ControlTransferCount() {
    std::lock_guard<std::mutex> lock(mutex_);
    return control_transfers_.size();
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

  zx_status_t UsbControlIn(uint8_t request_type, uint8_t request, uint16_t value, uint16_t index,
                           int64_t timeout, uint8_t* out_read_buffer, size_t read_size,
                           size_t* out_read_actual) {
    std::lock_guard<std::mutex> lock(mutex_);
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
    if (request == kUsbCdcAcmGetLineCoding) {
      const size_t target_len = control_in_override_len_.value_or(sizeof(line_coding_));
      const size_t len = std::min({read_size, sizeof(line_coding_), target_len});
      if (len > 0) {
        std::memcpy(out_read_buffer, &line_coding_, len);
      }
      *out_read_actual = len;
      return ZX_OK;
    }
    return ZX_ERR_NOT_SUPPORTED;
  }

  zx_status_t UsbControlOut(uint8_t request_type, uint8_t request, uint16_t value, uint16_t index,
                            int64_t timeout, const uint8_t* write_buffer, size_t write_size) {
    std::lock_guard<std::mutex> lock(mutex_);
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
        .data = std::move(data),
    });
    if (control_out_status_ != ZX_OK) {
      return control_out_status_;
    }
    if (request == kUsbCdcAcmSetLineCoding && write_buffer != nullptr &&
        write_size == sizeof(line_coding_)) {
      std::memcpy(&line_coding_, write_buffer, sizeof(line_coding_));
    }
    return ZX_OK;
  }

  void UsbRequestQueue(usb_request_t* request, const usb_request_complete_callback_t* completion) {
    banjo_request_queue_count_.fetch_add(1, std::memory_order_relaxed);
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

  zx_status_t UsbResetEndpoint(uint8_t ep_address) {
    std::lock_guard<std::mutex> lock(mutex_);
    reset_endpoint_calls_.push_back(ep_address);
    return reset_endpoint_status_;
  }

  zx_status_t UsbResetDevice() { return ZX_ERR_NOT_SUPPORTED; }

  size_t UsbGetMaxTransferSize(uint8_t ep_address) { return kUsbBufferSize; }

  uint32_t UsbGetDeviceId() { return 0; }

  void UsbGetDeviceDescriptor(usb_device_descriptor_t* out_desc) { *out_desc = {}; }

  zx_status_t UsbGetConfigurationDescriptorLength(uint8_t configuration, size_t* out_length) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  zx_status_t UsbGetConfigurationDescriptor(uint8_t configuration, uint8_t* out_desc_buffer,
                                            size_t desc_size, size_t* out_desc_actual) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  size_t UsbGetDescriptorsLength() { return sizeof(descriptors_); }

  void UsbGetDescriptors(uint8_t* out_descs_buffer, size_t descs_size, size_t* out_descs_actual) {
    *out_descs_actual = std::min(descs_size, sizeof(descriptors_));
    std::memcpy(out_descs_buffer, &descriptors_, *out_descs_actual);
  }

  zx_status_t UsbGetStringDescriptor(uint8_t desc_id, uint16_t lang_id, uint16_t* out_lang_id,
                                     uint8_t* out_string_buffer, size_t string_size,
                                     size_t* out_string_actual) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  zx_status_t UsbCancelAll(uint8_t ep_address) {
    banjo_cancel_all_count_.fetch_add(1, std::memory_order_relaxed);
    ADD_FAILURE() << "Legacy Banjo UsbCancelAll must not be called";
    return ZX_ERR_NOT_SUPPORTED;
  }

  uint64_t UsbGetCurrentFrame() { return 0; }

  size_t UsbGetRequestSize() {
    banjo_get_request_size_count_.fetch_add(1, std::memory_order_relaxed);
    ADD_FAILURE() << "Legacy Banjo UsbGetRequestSize must not be called";
    return 0;
  }

 private:
  compat::BanjoServer banjo_server_{ZX_PROTOCOL_USB, this, &usb_protocol_ops_};

  [[maybe_unused]] struct {
    usb_interface_descriptor_t comm_interface;
    usb_interface_descriptor_t data_interface;
    usb_endpoint_descriptor_t bulk_in;
    usb_endpoint_descriptor_t bulk_out;
  } __PACKED descriptors_ = {
      .comm_interface = {
          .b_length = sizeof(usb_interface_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
          .b_interface_number = kCommInterfaceNum,
          .b_alternate_setting = 0,
          .b_num_endpoints = 0,
          .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kComm),
          .b_interface_sub_class = fidl::ToUnderlying(fdescriptor::CdcSubclass::kAbstract),
          .b_interface_protocol = 1,
          .i_interface = 0,
      },
      .data_interface = {
          .b_length = sizeof(usb_interface_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
          .b_interface_number = kDataInterfaceNum,
          .b_alternate_setting = 0,
          .b_num_endpoints = 2,
          .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kCdc),
          .b_interface_sub_class = 0,
          .b_interface_protocol = 0,
          .i_interface = 0,
      },
      .bulk_in = {
          .b_length = sizeof(usb_endpoint_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
          .b_endpoint_address = kBulkInAddr,
          .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
          .w_max_packet_size = htole16(512),
          .b_interval = 0,
      },
      .bulk_out = {
          .b_length = sizeof(usb_endpoint_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
          .b_endpoint_address = kBulkOutAddr,
          .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
          .w_max_packet_size = htole16(512),
          .b_interval = 0,
      },
  };

  std::atomic<size_t> banjo_request_queue_count_{0};
  std::atomic<size_t> banjo_cancel_all_count_{0};
  std::atomic<size_t> banjo_get_request_size_count_{0};

  std::mutex mutex_;
  UsbCdcAcmLineCoding line_coding_ __TA_GUARDED(mutex_) = {};
  zx_status_t control_in_status_ __TA_GUARDED(mutex_) = ZX_OK;
  zx_status_t control_out_status_ __TA_GUARDED(mutex_) = ZX_OK;
  zx_status_t reset_endpoint_status_ __TA_GUARDED(mutex_) = ZX_OK;
  std::optional<size_t> control_in_override_len_ __TA_GUARDED(mutex_);
  std::vector<ControlTransfer> control_transfers_ __TA_GUARDED(mutex_);
  std::vector<uint8_t> reset_endpoint_calls_ __TA_GUARDED(mutex_);
};

struct BatchCompletionSpec {
  zx_status_t status = ZX_OK;
  std::variant<size_t, std::vector<uint8_t>> actual_or_data = size_t{0};
  std::optional<size_t> override_transfer_size;
  bool clear_request_data = false;
  bool unset_request_data = false;
  bool duplicate_region = false;
  std::optional<uint64_t> override_vmo_id;
  std::optional<uint64_t> override_region_offset;
};

class CustomFakeEndpoint : public fake_usb_endpoint::FakeEndpoint {
 public:
  ~CustomFakeEndpoint() override {
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> local_binding;
    {
      std::lock_guard<std::mutex> _(lock_);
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
    {
      std::lock_guard<std::mutex> _(lock_);
      queue_in_progress_ = true;
    }
    FakeEndpoint::QueueRequests(request, completer);
    {
      std::lock_guard<std::mutex> _(lock_);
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
      std::lock_guard<std::mutex> _(lock_);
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
      auto _ = fidl::SendEvent(*local_binding)->OnCompletion(std::move(completions));
    }
    cv_.notify_all();

    if (injected_error.has_value()) {
      completer.Reply(fit::as_error(*injected_error));
      return;
    }
    completer.Reply(fit::ok());
  }

  void FlushDeferredCancelCompletions(std::optional<size_t> max_count = std::nullopt) {
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> local_binding;
    std::vector<fendpoint::Completion> to_send;
    {
      std::lock_guard<std::mutex> _(lock_);
      local_binding = binding_ref_;
      const size_t count = std::min(max_count.value_or(deferred_cancel_completions_.size()),
                                    deferred_cancel_completions_.size());
      to_send.reserve(count);
      for (size_t i = 0; i < count; ++i) {
        to_send.push_back(std::move(deferred_cancel_completions_.front()));
        deferred_cancel_completions_.pop_front();
      }
    }
    if (!to_send.empty() && local_binding.has_value()) {
      auto _ = fidl::SendEvent(*local_binding)->OnCompletion(std::move(to_send));
    }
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
      auto _ = fidl::SendEvent(*local_binding)->OnCompletion(std::move(completions));
    }
  }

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

  void SendSpuriousCompletion(uint64_t vmo_id, zx_status_t status = ZX_OK,
                              size_t transfer_size = 0) {
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> local_binding;
    {
      std::lock_guard<std::mutex> _(lock_);
      local_binding = binding_ref_;
    }
    if (!local_binding.has_value()) {
      return;
    }
    frequest::BufferRegion region;
    region.vmo_id(vmo_id).offset(0).size(transfer_size);
    frequest::Request req;
    req.data(std::vector<frequest::BufferRegion>{std::move(region)});
    std::vector<fendpoint::Completion> completions;
    completions.emplace_back(std::move(fendpoint::Completion()
                                           .request(std::move(req))
                                           .status(status)
                                           .transfer_size(transfer_size)));
    auto _ = fidl::SendEvent(*local_binding)->OnCompletion(std::move(completions));
  }

  zx_status_t CompleteFrontWithSameBatchDuplicate(zx_status_t status, size_t transfer_size) {
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> local_binding;
    std::vector<fendpoint::Completion> completions;
    {
      std::lock_guard<std::mutex> _(lock_);
      local_binding = binding_ref_;
      std::optional<fendpoint::Completion> first = RequestCompleteLocked(status, transfer_size);
      if (!first.has_value() || !first->request().has_value() ||
          !first->request()->data().has_value() || first->request()->data()->empty()) {
        return ZX_ERR_OUT_OF_RANGE;
      }
      frequest::Request dup_req;
      dup_req.data(std::vector<frequest::BufferRegion>{first->request()->data()->at(0)});
      completions.emplace_back(std::move(*first));
      completions.emplace_back(std::move(fendpoint::Completion()
                                             .request(std::move(dup_req))
                                             .status(status)
                                             .transfer_size(transfer_size)));
    }
    if (!local_binding.has_value()) {
      return ZX_ERR_BAD_STATE;
    }
    auto _ = fidl::SendEvent(*local_binding)->OnCompletion(std::move(completions));
    return ZX_OK;
  }

  zx::result<uint64_t> PendingRequestVmoIdAt(size_t index) {
    std::lock_guard<std::mutex> _(lock_);
    if (index >= requests_.size()) {
      return zx::error(ZX_ERR_OUT_OF_RANGE);
    }
    const auto& regions = requests_[index].data();
    if (!regions.has_value() || regions->empty() || !regions->at(0).vmo_id().has_value()) {
      return zx::error(ZX_ERR_IO_INVALID);
    }
    return zx::ok(*regions->at(0).vmo_id());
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
    const auto& regions = request.data();
    if (!regions.has_value() || regions->size() != 1) {
      return zx::error(ZX_ERR_IO_INVALID);
    }
    const auto& region_size = regions->at(0).size();
    if (!region_size.has_value()) {
      return zx::error(ZX_ERR_IO_INVALID);
    }
    return zx::ok(*region_size);
  }

  zx::result<uint64_t> PendingRequestOffsetAt(size_t index) {
    std::lock_guard<std::mutex> _(lock_);
    if (index >= requests_.size()) {
      return zx::error(ZX_ERR_OUT_OF_RANGE);
    }
    const frequest::Request& request = requests_[index];
    const auto& regions = request.data();
    if (!regions.has_value() || regions->size() != 1) {
      return zx::error(ZX_ERR_IO_INVALID);
    }
    const auto& region_offset = regions->at(0).offset();
    if (!region_offset.has_value()) {
      return zx::error(ZX_ERR_IO_INVALID);
    }
    return zx::ok(*region_offset);
  }

  void set_max_registered_vmos(std::optional<size_t> max_vmos) {
    std::lock_guard<std::mutex> _(lock_);
    max_registered_vmos_ = max_vmos;
  }

  void set_cancel_all_error(std::optional<zx_status_t> status, bool clear_requests = true) {
    std::lock_guard<std::mutex> _(lock_);
    cancel_all_error_ = status;
    clear_requests_on_cancel_error_ = clear_requests;
  }

  void set_defer_cancel_completions(bool defer) {
    std::lock_guard<std::mutex> _(lock_);
    defer_cancel_completions_ = defer;
  }

  size_t RegisteredVmoCount() {
    std::lock_guard<std::mutex> _(lock_);
    return vmos_.size();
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

  size_t DeferredCancelCompletionCount() {
    std::lock_guard<std::mutex> _(lock_);
    return deferred_cancel_completions_.size();
  }

  // Must NOT be called on env_dispatcher_ (call from the main test thread).
  void WaitForPendingRequests(size_t min_pending) {
    std::unique_lock<std::mutex> lock(lock_);
    cv_.wait(lock, [&] __TA_REQUIRES(lock_) {
      return !queue_in_progress_ && requests_.size() >= min_pending;
    });
  }

  // Must NOT be called on env_dispatcher_ (call from the main test thread).
  void WaitForTotalQueued(size_t min_total) {
    std::unique_lock<std::mutex> lock(lock_);
    cv_.wait(lock, [&] __TA_REQUIRES(lock_) {
      return !queue_in_progress_ && total_queued_count_ >= min_total;
    });
  }

  // Must NOT be called on env_dispatcher_ (call from the main test thread).
  void WaitForCancelAll(size_t min_cancels) {
    std::unique_lock<std::mutex> lock(lock_);
    cv_.wait(lock, [&] __TA_REQUIRES(lock_) { return cancel_all_count_ >= min_cancels; });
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
      std::lock_guard<std::mutex> lock(custom_lock_);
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
    std::lock_guard<std::mutex> lock(custom_lock_);
    connect_errors_[ep_addr] = status;
  }

 private:
  std::mutex custom_lock_;
  std::map<uint8_t, zx_status_t> connect_errors_ __TA_GUARDED(custom_lock_);
};

class UsbCdcAcmTestEnvironment : public fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    async_dispatcher_t* dispatcher = fdf::Dispatcher::GetCurrent()->async_dispatcher();
    device_server_.Initialize(component::kDefaultInstance, std::nullopt,
                              fake_usb_.GetBanjoConfig());
    const zx_status_t status = device_server_.Serve(dispatcher, &to_driver_vfs);
    if (status != ZX_OK) {
      return zx::error(status);
    }
    return to_driver_vfs.AddService<fuchsia_hardware_usb::UsbService>(
        fuchsia_hardware_usb::UsbService::InstanceHandler({
            .device = usb_fidl_bindings_.CreateHandler(&usb_fidl_provider_, dispatcher,
                                                       fidl::kIgnoreBindingClosure),
        }));
  }

  FakeUsbDevice& fake_usb() { return fake_usb_; }
  CustomUsbFidlProvider& usb_fidl() { return usb_fidl_provider_; }

 private:
  // Declare server implementations before their FIDL bindings and DeviceServer so bindings tear
  // down first in reverse destruction order.
  FakeUsbDevice fake_usb_;
  CustomUsbFidlProvider usb_fidl_provider_{fdf::Dispatcher::GetCurrent()->async_dispatcher()};
  fidl::ServerBindingGroup<fuchsia_hardware_usb::Usb> usb_fidl_bindings_;
  compat::DeviceServer device_server_;
};

class FixtureConfig final {
 public:
  using DriverType = UsbCdcAcmDevice;
  using EnvironmentType = UsbCdcAcmTestEnvironment;
};

class ClientEventHandler : public fdf::WireAsyncEventHandler<fserialimpl::Device> {
 public:
  void on_fidl_error(fidl::UnbindInfo info) override { unbind_info_ = info; }
  void handle_unknown_event(fidl::UnknownEventMetadata<fserialimpl::Device> metadata) override {}

  const std::optional<fidl::UnbindInfo>& unbind_info() const { return unbind_info_; }

 private:
  std::optional<fidl::UnbindInfo> unbind_info_;
};

struct PendingRead {
  bool done = false;
  zx_status_t transport_status = ZX_OK;
  zx_status_t status = ZX_ERR_INTERNAL;
  std::vector<uint8_t> data;
};

struct PendingWrite {
  bool done = false;
  zx_status_t transport_status = ZX_OK;
  zx_status_t status = ZX_ERR_INTERNAL;
};

struct PendingCancelAll {
  bool done = false;
  zx_status_t transport_status = ZX_OK;
};

CustomFakeEndpoint* GetFakeEndpoint(fdf_testing::ForegroundDriverTest<FixtureConfig>& driver_test,
                                    uint8_t ep_addr) {
  CustomFakeEndpoint* ep = nullptr;
  driver_test.RunInEnvironmentTypeContext(
      [&](UsbCdcAcmTestEnvironment& env) { ep = &env.usb_fidl().fake_endpoint(ep_addr); });
  return ep;
}

void WaitForClientCloseUnbind(fdf_testing::ForegroundDriverTest<FixtureConfig>& driver_test,
                              uint8_t ep_addr) {
  driver_test.runtime().RunUntilIdle();
  GetFakeEndpoint(driver_test, ep_addr)->WaitForUnbind();
}

void AssertZeroBanjoDataPathCalls(fdf_testing::ForegroundDriverTest<FixtureConfig>& driver_test) {
  driver_test.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
    EXPECT_EQ(env.fake_usb().banjo_request_queue_count(), 0u);
    EXPECT_EQ(env.fake_usb().banjo_cancel_all_count(), 0u);
    EXPECT_EQ(env.fake_usb().banjo_get_request_size_count(), 0u);
  });
}

template <typename ResultT>
zx_status_t ExtractStatus(const ResultT& result) {
  if (!result.ok()) {
    return result.status();
  }
  if (result->is_error()) {
    return result->error_value();
  }
  return ZX_OK;
}

class UsbCdcAcmDeviceTest : public ::testing::Test {
 public:
  void SetUp() override {
    ASSERT_OK(driver_test_.StartDriver().status_value());
    driver_started_ = true;
    Endpoint(kBulkInAddr)->WaitForPendingRequests(kReadRequestCount);

    zx::result client =
        driver_test_.Connect<fserialimpl::Service::Device>(UsbCdcAcmDevice::kDriverName);
    ASSERT_OK(client.status_value());
    client_.Bind(*std::move(client), fdf::Dispatcher::GetCurrent()->get(), &client_event_handler_);
  }

  void TearDown() override {
    AssertZeroBanjoDataPathCalls(driver_test_);
    client_ = {};
    if (driver_started_) {
      ASSERT_OK(driver_test_.StopDriver().status_value());
      driver_started_ = false;
    }
  }

 protected:
  CustomFakeEndpoint* Endpoint(uint8_t ep_addr) { return GetFakeEndpoint(driver_test_, ep_addr); }

  void RunUntil(fit::function<bool()> condition) {
    driver_test_.runtime().RunUntil(std::move(condition), zx::duration::infinite());
  }

  void CompleteRequest(uint8_t ep_addr, zx_status_t status, size_t actual) {
    driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
      env.usb_fidl().fake_endpoint(ep_addr).RequestComplete(status, actual);
    });
    driver_test_.runtime().RunUntilIdle();
  }

  void CompleteRequest(uint8_t ep_addr, zx_status_t status, std::vector<uint8_t> data) {
    driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
      env.usb_fidl().fake_endpoint(ep_addr).RequestComplete(status, std::move(data));
    });
    driver_test_.runtime().RunUntilIdle();
  }

  void CompleteBatch(uint8_t ep_addr, std::vector<BatchCompletionSpec> specs) {
    driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
      env.usb_fidl().fake_endpoint(ep_addr).CompleteBatch(std::move(specs));
    });
    driver_test_.runtime().RunUntilIdle();
  }

  void StartRead(PendingRead& out, std::vector<std::string>* order = nullptr,
                 std::string tag = "") {
    fdf::Arena arena('TEST');
    client_.buffer(arena)->Read().ThenExactlyOnce(
        [&out, order,
         tag = std::move(tag)](fdf::WireUnownedResult<fserialimpl::Device::Read>& result) {
          out.transport_status = result.status();
          if (!result.ok()) {
            out.status = result.status();
          } else if (result->is_error()) {
            out.status = result->error_value();
          } else {
            out.status = ZX_OK;
            const auto& view = result->value()->data;
            out.data.assign(view.begin(), view.end());
          }
          out.done = true;
          if (order != nullptr) {
            order->push_back(tag);
          }
        });
  }

  void StartWrite(std::vector<uint8_t>& data, PendingWrite& out,
                  std::vector<std::string>* order = nullptr, std::string tag = "") {
    fdf::Arena arena('TEST');
    client_.buffer(arena)
        ->Write(fidl::VectorView<uint8_t>::FromExternal(data))
        .ThenExactlyOnce([&out, order, tag = std::move(tag)](
                             fdf::WireUnownedResult<fserialimpl::Device::Write>& result) {
          out.transport_status = result.status();
          out.status = ExtractStatus(result);
          out.done = true;
          if (order != nullptr) {
            order->push_back(tag);
          }
        });
  }

  void StartCancelAll(PendingCancelAll& out, std::vector<std::string>* order = nullptr,
                      std::string tag = "") {
    fdf::Arena arena('TEST');
    client_.buffer(arena)->CancelAll().ThenExactlyOnce(
        [&out, order,
         tag = std::move(tag)](fdf::WireUnownedResult<fserialimpl::Device::CancelAll>& result) {
          out.transport_status = result.status();
          out.done = true;
          if (order != nullptr) {
            order->push_back(tag);
          }
        });
  }

  // Sends GetInfo() on the FIFO driver channel and waits for the reply, serving as a causal
  // barrier confirming all prior client requests have been processed by the driver dispatcher.
  void SyncBarrierGetInfo() {
    bool done = false;
    fdf::Arena arena('TEST');
    client_.buffer(arena)->GetInfo().ThenExactlyOnce(
        [&](fdf::WireUnownedResult<fserialimpl::Device::GetInfo>& result) {
          done = true;
          EXPECT_TRUE(result.ok()) << result.FormatDescription();
          if (result.ok()) {
            EXPECT_TRUE(result->is_ok());
            if (result->is_ok()) {
              EXPECT_EQ(result->value()->info.serial_class, fserial::Class::kGeneric);
            }
          }
        });
    RunUntil([&]() { return done; });
  }

  zx_status_t SyncConfig(uint32_t baud_rate, uint32_t flags) {
    bool done = false;
    zx_status_t status = ZX_ERR_INTERNAL;
    fdf::Arena arena('TEST');
    client_.buffer(arena)
        ->Config(baud_rate, flags)
        .ThenExactlyOnce([&](fdf::WireUnownedResult<fserialimpl::Device::Config>& result) {
          status = ExtractStatus(result);
          done = true;
        });
    RunUntil([&]() { return done; });
    return status;
  }

  zx_status_t SyncEnable(bool enable) {
    bool done = false;
    zx_status_t status = ZX_ERR_INTERNAL;
    fdf::Arena arena('TEST');
    client_.buffer(arena)->Enable(enable).ThenExactlyOnce(
        [&](fdf::WireUnownedResult<fserialimpl::Device::Enable>& result) {
          status = ExtractStatus(result);
          done = true;
        });
    RunUntil([&]() { return done; });
    return status;
  }

  // Issues a full-pool write to prove all kWriteRequestCount bulk OUT requests are available.
  void VerifyFullWritePoolHealthy() {
    std::vector<uint8_t> payload =
        MakePattern(static_cast<size_t>(kWriteRequestCount) * kUsbBufferSize, 0x33, 5);
    CustomFakeEndpoint* bulk_out = Endpoint(kBulkOutAddr);
    const size_t total_before = bulk_out->TotalQueuedCount();

    PendingWrite write;
    StartWrite(payload, write);
    driver_test_.runtime().RunUntilIdle();
    bulk_out->WaitForTotalQueued(total_before + kWriteRequestCount);
    EXPECT_EQ(bulk_out->pending_request_count(), static_cast<size_t>(kWriteRequestCount));

    std::vector<uint8_t> sent_data;
    sent_data.reserve(payload.size());
    std::vector<BatchCompletionSpec> specs;
    specs.reserve(kWriteRequestCount);
    for (int32_t i = 0; i < kWriteRequestCount; ++i) {
      zx::result<uint64_t> offset = bulk_out->PendingRequestOffsetAt(i);
      ASSERT_OK(offset.status_value());
      EXPECT_EQ(*offset, 0u);

      zx::result<std::vector<uint8_t>> chunk = bulk_out->ReadPendingRequestDataAt(i);
      ASSERT_OK(chunk.status_value());
      EXPECT_EQ(chunk->size(), kUsbBufferSize);
      sent_data.insert(sent_data.end(), chunk->begin(), chunk->end());
      specs.push_back(BatchCompletionSpec{.status = ZX_OK, .actual_or_data = chunk->size()});
    }
    EXPECT_EQ(sent_data, payload);

    CompleteBatch(kBulkOutAddr, std::move(specs));
    RunUntil([&]() { return write.done; });
    EXPECT_OK(write.status);
    EXPECT_EQ(bulk_out->pending_request_count(), 0u);
  }

  fdf_testing::ForegroundDriverTest<FixtureConfig> driver_test_;
  ClientEventHandler client_event_handler_;
  fdf::WireClient<fserialimpl::Device> client_;
  bool driver_started_ = false;
};

TEST_F(UsbCdcAcmDeviceTest, Lifetime) {
  CustomFakeEndpoint* bulk_in = Endpoint(kBulkInAddr);
  CustomFakeEndpoint* bulk_out = Endpoint(kBulkOutAddr);

  EXPECT_EQ(bulk_in->ConnectCount(), 1u);
  EXPECT_EQ(bulk_out->ConnectCount(), 1u);
  EXPECT_EQ(bulk_in->RegisteredVmoCount(), static_cast<size_t>(kReadRequestCount));
  EXPECT_EQ(bulk_out->RegisteredVmoCount(), static_cast<size_t>(kWriteRequestCount));
  EXPECT_EQ(bulk_in->pending_request_count(), static_cast<size_t>(kReadRequestCount));
  EXPECT_EQ(bulk_in->TotalQueuedCount(), static_cast<size_t>(kReadRequestCount));
  EXPECT_EQ(bulk_out->pending_request_count(), 0u);
  EXPECT_EQ(bulk_out->TotalQueuedCount(), 0u);

  for (int32_t i = 0; i < kReadRequestCount; ++i) {
    zx::result<uint64_t> offset = bulk_in->PendingRequestOffsetAt(i);
    ASSERT_OK(offset.status_value());
    EXPECT_EQ(*offset, 0u);

    zx::result<size_t> size = bulk_in->PendingRequestBufferSizeAt(i);
    ASSERT_OK(size.status_value());
    EXPECT_EQ(*size, kUsbBufferSize);
  }

  client_ = {};
  ASSERT_OK(driver_test_.StopDriver().status_value());
  driver_started_ = false;

  EXPECT_EQ(bulk_in->CancelAllCount(), 1u);
  EXPECT_EQ(bulk_out->CancelAllCount(), 1u);
  EXPECT_EQ(bulk_in->pending_request_count(), 0u);
  EXPECT_EQ(bulk_out->pending_request_count(), 0u);
  WaitForClientCloseUnbind(driver_test_, kBulkInAddr);
  WaitForClientCloseUnbind(driver_test_, kBulkOutAddr);
  AssertZeroBanjoDataPathCalls(driver_test_);
}

TEST_F(UsbCdcAcmDeviceTest, RequestLengthIsBytesCopied) {
  std::vector<uint8_t> write_data = MakePattern(kWriteSize, 0, 1);
  CustomFakeEndpoint* bulk_out = Endpoint(kBulkOutAddr);

  PendingWrite write;
  StartWrite(write_data, write);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(kExpectedWriteRequests);

  EXPECT_EQ(bulk_out->pending_request_count(), kExpectedWriteRequests);
  EXPECT_EQ(bulk_out->TotalQueuedCount(), kExpectedWriteRequests);

  std::vector<uint8_t> sent_data;
  sent_data.reserve(write_data.size());
  std::vector<size_t> lengths;
  lengths.reserve(kExpectedWriteRequests);
  for (size_t i = 0; i < kExpectedWriteRequests; ++i) {
    const size_t expected_length =
        std::min<size_t>(write_data.size() - sent_data.size(), kUsbBufferSize);

    zx::result<uint64_t> offset = bulk_out->PendingRequestOffsetAt(i);
    ASSERT_OK(offset.status_value());
    EXPECT_EQ(*offset, 0u);

    zx::result<size_t> req_len = bulk_out->PendingRequestBufferSizeAt(i);
    ASSERT_OK(req_len.status_value());
    EXPECT_LE(*req_len, kUsbBufferSize);
    EXPECT_EQ(*req_len, expected_length);

    zx::result<std::vector<uint8_t>> chunk = bulk_out->ReadPendingRequestDataAt(i);
    ASSERT_OK(chunk.status_value());
    EXPECT_EQ(chunk->size(), expected_length);
    sent_data.insert(sent_data.end(), chunk->begin(), chunk->end());
    lengths.push_back(expected_length);
  }
  EXPECT_EQ(sent_data, write_data);

  SyncBarrierGetInfo();
  EXPECT_FALSE(write.done);

  for (size_t len : lengths) {
    CompleteRequest(kBulkOutAddr, ZX_OK, len);
  }

  RunUntil([&]() { return write.done; });
  EXPECT_OK(write.status);
  EXPECT_EQ(bulk_out->pending_request_count(), 0u);
}

TEST_F(UsbCdcAcmDeviceTest, WriteCompleteRefillsRemainingData) {
  constexpr size_t kLargeWriteSize = (kWriteRequestCount + 1) * kUsbBufferSize + 808;
  constexpr size_t kTotalRequests = (kLargeWriteSize + kUsbBufferSize - 1) / kUsbBufferSize;
  std::vector<uint8_t> write_data = MakePattern(kLargeWriteSize, 7, 31);
  CustomFakeEndpoint* bulk_out = Endpoint(kBulkOutAddr);

  PendingWrite write;
  StartWrite(write_data, write);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(kWriteRequestCount);

  std::vector<uint8_t> sent_data;
  sent_data.reserve(write_data.size());
  for (size_t req_idx = 0; req_idx < kTotalRequests; ++req_idx) {
    const size_t expected_total =
        std::min<size_t>(kTotalRequests, static_cast<size_t>(kWriteRequestCount) + req_idx);
    bulk_out->WaitForTotalQueued(expected_total);
    bulk_out->WaitForPendingRequests(1);

    const size_t expected_length =
        std::min<size_t>(write_data.size() - sent_data.size(), kUsbBufferSize);

    zx::result<uint64_t> offset = bulk_out->PendingRequestOffsetAt(0);
    ASSERT_OK(offset.status_value());
    EXPECT_EQ(*offset, 0u);

    zx::result<size_t> req_len = bulk_out->PendingRequestBufferSizeAt(0);
    ASSERT_OK(req_len.status_value());
    EXPECT_LE(*req_len, kUsbBufferSize);
    EXPECT_EQ(*req_len, expected_length);

    zx::result<std::vector<uint8_t>> chunk = bulk_out->ReadPendingRequestDataAt(0);
    ASSERT_OK(chunk.status_value());
    EXPECT_EQ(chunk->size(), expected_length);
    sent_data.insert(sent_data.end(), chunk->begin(), chunk->end());

    CompleteRequest(kBulkOutAddr, ZX_OK, expected_length);
    if (req_idx + 1 < kTotalRequests) {
      EXPECT_FALSE(write.done);
    }
  }

  RunUntil([&]() { return write.done; });
  EXPECT_OK(write.status);
  EXPECT_EQ(sent_data, write_data);
  EXPECT_EQ(bulk_out->TotalQueuedCount(), kTotalRequests);
  EXPECT_EQ(bulk_out->pending_request_count(), 0u);
}

TEST_F(UsbCdcAcmDeviceTest, WriteEmptyDataCompletesImmediately) {
  std::vector<uint8_t> empty_data;
  CustomFakeEndpoint* bulk_out = Endpoint(kBulkOutAddr);

  PendingWrite write;
  StartWrite(empty_data, write);
  RunUntil([&]() { return write.done; });
  EXPECT_OK(write.status);
  EXPECT_EQ(bulk_out->TotalQueuedCount(), 0u);
  EXPECT_EQ(bulk_out->pending_request_count(), 0u);
}

TEST_F(UsbCdcAcmDeviceTest, WriteWhileWritePendingReturnsAlreadyBound) {
  std::vector<uint8_t> first_data = MakePattern(128, 0x10, 1);
  std::vector<uint8_t> second_data = MakePattern(64, 0x80, 1);
  CustomFakeEndpoint* bulk_out = Endpoint(kBulkOutAddr);

  PendingWrite first_write;
  PendingWrite second_write;
  StartWrite(first_data, first_write);
  StartWrite(second_data, second_write);

  RunUntil([&]() { return second_write.done; });
  EXPECT_STATUS(second_write.status, ZX_ERR_ALREADY_BOUND);
  EXPECT_FALSE(first_write.done);

  bulk_out->WaitForPendingRequests(1);
  EXPECT_EQ(bulk_out->TotalQueuedCount(), 1u);
  zx::result<std::vector<uint8_t>> chunk = bulk_out->ReadPendingRequestDataAt(0);
  ASSERT_OK(chunk.status_value());
  EXPECT_EQ(*chunk, first_data);

  CompleteRequest(kBulkOutAddr, ZX_OK, first_data.size());
  RunUntil([&]() { return first_write.done; });
  EXPECT_OK(first_write.status);

  // Subsequent write succeeds once the first write finishes.
  PendingWrite third_write;
  StartWrite(second_data, third_write);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForTotalQueued(2);
  zx::result<std::vector<uint8_t>> chunk2 = bulk_out->ReadPendingRequestDataAt(0);
  ASSERT_OK(chunk2.status_value());
  EXPECT_EQ(*chunk2, second_data);
  CompleteRequest(kBulkOutAddr, ZX_OK, second_data.size());
  RunUntil([&]() { return third_write.done; });
  EXPECT_OK(third_write.status);
}

TEST_F(UsbCdcAcmDeviceTest, WriteBatchedCompletionsRefillAndComplete) {
  constexpr size_t kRefillChunks = 3;
  constexpr size_t kTotalWriteSize =
      ((static_cast<size_t>(kWriteRequestCount) + kRefillChunks - 1) * kUsbBufferSize) + 123;
  constexpr size_t kTotalRequests = kWriteRequestCount + kRefillChunks;
  std::vector<uint8_t> write_data = MakePattern(kTotalWriteSize, 0x41, 13);
  CustomFakeEndpoint* bulk_out = Endpoint(kBulkOutAddr);

  PendingWrite write;
  StartWrite(write_data, write);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(kWriteRequestCount);

  std::vector<uint8_t> sent_data;
  sent_data.reserve(write_data.size());
  for (int32_t i = 0; i < kWriteRequestCount; ++i) {
    zx::result<std::vector<uint8_t>> chunk = bulk_out->ReadPendingRequestDataAt(i);
    ASSERT_OK(chunk.status_value());
    EXPECT_EQ(chunk->size(), kUsbBufferSize);
    sent_data.insert(sent_data.end(), chunk->begin(), chunk->end());
  }

  // Complete 4 requests in one batch: 3 refill the remaining chunks, the 4th returns to the pool.
  CompleteBatch(kBulkOutAddr,
                {
                    BatchCompletionSpec{.status = ZX_OK, .actual_or_data = kUsbBufferSize},
                    BatchCompletionSpec{.status = ZX_OK, .actual_or_data = kUsbBufferSize},
                    BatchCompletionSpec{.status = ZX_OK, .actual_or_data = kUsbBufferSize},
                    BatchCompletionSpec{.status = ZX_OK, .actual_or_data = kUsbBufferSize},
                });
  bulk_out->WaitForTotalQueued(kTotalRequests);
  // 4 original still pending + 3 refilled = 7 pending.
  EXPECT_EQ(bulk_out->pending_request_count(), static_cast<size_t>(kWriteRequestCount - 1));
  EXPECT_FALSE(write.done);

  for (size_t i = 0; i < kRefillChunks; ++i) {
    const size_t pending_idx = 4 + i;
    zx::result<uint64_t> offset = bulk_out->PendingRequestOffsetAt(pending_idx);
    ASSERT_OK(offset.status_value());
    EXPECT_EQ(*offset, 0u);

    zx::result<std::vector<uint8_t>> chunk = bulk_out->ReadPendingRequestDataAt(pending_idx);
    ASSERT_OK(chunk.status_value());
    sent_data.insert(sent_data.end(), chunk->begin(), chunk->end());
  }
  EXPECT_EQ(sent_data, write_data);

  // Complete all 7 remaining requests in a single batch.
  std::vector<BatchCompletionSpec> final_batch;
  final_batch.reserve(7);
  for (size_t i = 0; i < 6; ++i) {
    final_batch.push_back(BatchCompletionSpec{.status = ZX_OK, .actual_or_data = kUsbBufferSize});
  }
  final_batch.push_back(BatchCompletionSpec{.status = ZX_OK, .actual_or_data = size_t{123}});
  CompleteBatch(kBulkOutAddr, std::move(final_batch));

  RunUntil([&]() { return write.done; });
  EXPECT_OK(write.status);
  EXPECT_EQ(bulk_out->pending_request_count(), 0u);

  VerifyFullWritePoolHealthy();
}

TEST_F(UsbCdcAcmDeviceTest, WriteErrorCancelsRemainingRequestsAndFailsWrite) {
  std::vector<uint8_t> write_data = MakePattern(size_t{3} * kUsbBufferSize, 0x22, 3);
  CustomFakeEndpoint* bulk_out = Endpoint(kBulkOutAddr);

  PendingWrite write;
  StartWrite(write_data, write);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(3);

  // Non-terminal error on the first request triggers FIDL CancelAll for the remaining 2 requests
  // and must preserve ZX_ERR_IO (not overwrite with ZX_ERR_CANCELED).
  CompleteRequest(kBulkOutAddr, ZX_ERR_IO, size_t{0});

  RunUntil([&]() { return write.done; });
  EXPECT_STATUS(write.status, ZX_ERR_IO);
  EXPECT_EQ(bulk_out->CancelAllCount(), 1u);
  EXPECT_EQ(bulk_out->pending_request_count(), 0u);

  VerifyFullWritePoolHealthy();
}

TEST_F(UsbCdcAcmDeviceTest, WriteBatchedSuccessThenErrorAbortsRefillWithoutLeaking) {
  constexpr size_t kTotalWriteSize = (static_cast<size_t>(kWriteRequestCount) + 2) * kUsbBufferSize;
  std::vector<uint8_t> write_data = MakePattern(kTotalWriteSize, 0x55, 7);
  CustomFakeEndpoint* bulk_out = Endpoint(kBulkOutAddr);

  PendingWrite write;
  StartWrite(write_data, write);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(kWriteRequestCount);

  // Batch delivers 2 successes (which prepare refills in to_queue) followed by ZX_ERR_IO in the
  // same OnCompletion event. The prepared refills must be aborted and returned to the pool without
  // ever being queued, and the remaining 5 in-flight requests canceled.
  CompleteBatch(kBulkOutAddr,
                {
                    BatchCompletionSpec{.status = ZX_OK, .actual_or_data = kUsbBufferSize},
                    BatchCompletionSpec{.status = ZX_OK, .actual_or_data = kUsbBufferSize},
                    BatchCompletionSpec{.status = ZX_ERR_IO, .actual_or_data = size_t{0}},
                });

  RunUntil([&]() { return write.done; });
  EXPECT_STATUS(write.status, ZX_ERR_IO);
  EXPECT_EQ(bulk_out->TotalQueuedCount(), static_cast<size_t>(kWriteRequestCount));
  EXPECT_EQ(bulk_out->CancelAllCount(), 1u);
  EXPECT_EQ(bulk_out->pending_request_count(), 0u);

  VerifyFullWritePoolHealthy();
}

TEST_F(UsbCdcAcmDeviceTest, WriteIoNotPresentFailsWriteWithoutCancel) {
  std::vector<uint8_t> write_data = MakePattern(size_t{3} * kUsbBufferSize, 0x77, 1);
  CustomFakeEndpoint* bulk_out = Endpoint(kBulkOutAddr);

  PendingWrite write;
  StartWrite(write_data, write);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(3);

  CompleteRequest(kBulkOutAddr, ZX_ERR_IO_NOT_PRESENT, size_t{0});
  SyncBarrierGetInfo();
  EXPECT_FALSE(write.done);
  EXPECT_EQ(bulk_out->CancelAllCount(), 0u);
  EXPECT_EQ(bulk_out->pending_request_count(), 2u);

  CompleteBatch(
      kBulkOutAddr,
      {
          BatchCompletionSpec{.status = ZX_ERR_IO_NOT_PRESENT, .actual_or_data = size_t{0}},
          BatchCompletionSpec{.status = ZX_ERR_IO_NOT_PRESENT, .actual_or_data = size_t{0}},
      });
  RunUntil([&]() { return write.done; });
  EXPECT_STATUS(write.status, ZX_ERR_IO_NOT_PRESENT);
  EXPECT_EQ(bulk_out->CancelAllCount(), 0u);
  EXPECT_EQ(bulk_out->pending_request_count(), 0u);
}

TEST_F(UsbCdcAcmDeviceTest, WriteIoRefusedResetsEndpointAndRecovers) {
  CustomFakeEndpoint* bulk_out = Endpoint(kBulkOutAddr);
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbCdcAcmTestEnvironment& env) { env.fake_usb().TakeControlTransfers(); });

  // 1. Direct ZX_ERR_IO_REFUSED resets bulk OUT, sends CLEAR_FEATURE(ENDPOINT_HALT), and leaves
  // the pool healthy.
  std::vector<uint8_t> write_data1 = MakePattern(size_t{2} * kUsbBufferSize, 0x41, 1);
  PendingWrite write1;
  StartWrite(write_data1, write1);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(2);

  CompleteRequest(kBulkOutAddr, ZX_ERR_IO_REFUSED, size_t{0});
  RunUntil([&]() { return write1.done; });
  EXPECT_STATUS(write1.status, ZX_ERR_IO_REFUSED);

  std::vector<uint8_t> resets;
  std::vector<ControlTransfer> transfers;
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
    resets = env.fake_usb().TakeResetEndpointCalls();
    transfers = env.fake_usb().TakeControlTransfers();
  });
  EXPECT_EQ(resets, (std::vector<uint8_t>{kBulkOutAddr}));
  ASSERT_EQ(transfers.size(), 1u);
  EXPECT_FALSE(transfers[0].is_in);
  EXPECT_EQ(transfers[0].request_type, kStandardEndpointOut);
  EXPECT_EQ(transfers[0].request, fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature));
  EXPECT_EQ(transfers[0].value, fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt));
  EXPECT_EQ(transfers[0].index, kBulkOutAddr);
  EXPECT_EQ(transfers[0].length, 0u);
  VerifyFullWritePoolHealthy();

  // 2. ZX_ERR_IO_REFUSED arriving after an earlier error already set write_context_->status must
  // still reset the bulk OUT endpoint and clear halt once all in-flight requests drain.
  std::vector<uint8_t> write_data2 = MakePattern(size_t{2} * kUsbBufferSize, 0x51, 3);
  PendingWrite write2;
  StartWrite(write_data2, write2);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(2);

  CompleteBatch(kBulkOutAddr,
                {
                    BatchCompletionSpec{.status = ZX_ERR_IO, .actual_or_data = size_t{0}},
                    BatchCompletionSpec{.status = ZX_ERR_IO_REFUSED, .actual_or_data = size_t{0}},
                });
  RunUntil([&]() { return write2.done; });
  EXPECT_STATUS(write2.status, ZX_ERR_IO);

  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
    resets = env.fake_usb().TakeResetEndpointCalls();
    transfers = env.fake_usb().TakeControlTransfers();
  });
  EXPECT_EQ(resets, (std::vector<uint8_t>{kBulkOutAddr}));
  ASSERT_EQ(transfers.size(), 1u);
  EXPECT_EQ(transfers[0].request, fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature));
  EXPECT_EQ(transfers[0].index, kBulkOutAddr);
  VerifyFullWritePoolHealthy();
}

TEST_F(UsbCdcAcmDeviceTest, ReadBufferedSingleAndMultiChunkWithPartialOffset) {
  CustomFakeEndpoint* bulk_in = Endpoint(kBulkInAddr);

  // 1. Single buffered chunk completes before Read() is issued.
  const std::vector<uint8_t> single_chunk = MakePattern(100, 0x11, 3);
  CompleteRequest(kBulkInAddr, ZX_OK, single_chunk);
  EXPECT_EQ(bulk_in->pending_request_count(), static_cast<size_t>(kReadRequestCount - 1));

  PendingRead read0;
  StartRead(read0);
  RunUntil([&]() { return read0.done; });
  EXPECT_OK(read0.status);
  EXPECT_EQ(read0.data, single_chunk);
  bulk_in->WaitForTotalQueued(kReadRequestCount + 1);
  EXPECT_EQ(bulk_in->pending_request_count(), static_cast<size_t>(kReadRequestCount));

  // 2. Multi-chunk exceeding fuchsia_io::wire::kMaxBuf (8192 bytes) so the 5th buffered request
  //    is only partially consumed by the first Read() and must stay buffered (not re-queued).
  constexpr size_t kMaxReadBuf = fuchsia_io::wire::kMaxBuf;
  static_assert(kMaxReadBuf == 8192);
  constexpr size_t kChunkLen = 2000;
  constexpr size_t kPartialChunkLen = 500;
  constexpr size_t kFirstReadFromPartial = kMaxReadBuf - (4 * kChunkLen);  // 192 bytes
  static_assert(kFirstReadFromPartial > 0 && kFirstReadFromPartial < kPartialChunkLen);

  std::vector<uint8_t> all_buffered;
  std::vector<BatchCompletionSpec> initial_chunks;
  for (size_t i = 0; i < 4; ++i) {
    std::vector<uint8_t> chunk = MakePattern(kChunkLen, static_cast<uint8_t>(0x20 + (i * 17)), 1);
    all_buffered.insert(all_buffered.end(), chunk.begin(), chunk.end());
    initial_chunks.push_back(
        BatchCompletionSpec{.status = ZX_OK, .actual_or_data = std::move(chunk)});
  }
  std::vector<uint8_t> partial_chunk = MakePattern(kPartialChunkLen, 0xA0, 5);
  all_buffered.insert(all_buffered.end(), partial_chunk.begin(), partial_chunk.end());
  initial_chunks.push_back(
      BatchCompletionSpec{.status = ZX_OK, .actual_or_data = std::move(partial_chunk)});

  CompleteBatch(kBulkInAddr, std::move(initial_chunks));
  EXPECT_EQ(bulk_in->pending_request_count(), static_cast<size_t>(kReadRequestCount - 5));

  const size_t queued_before_read1 = bulk_in->TotalQueuedCount();
  PendingRead read1;
  StartRead(read1);
  RunUntil([&]() { return read1.done; });
  EXPECT_OK(read1.status);
  ASSERT_EQ(read1.data.size(), kMaxReadBuf);
  EXPECT_TRUE(std::equal(read1.data.begin(), read1.data.end(), all_buffered.begin()));

  // Only the 4 fully consumed chunks are re-queued; the partially consumed 5th stays buffered.
  bulk_in->WaitForTotalQueued(queued_before_read1 + 4);
  EXPECT_EQ(bulk_in->TotalQueuedCount(), queued_before_read1 + 4);
  EXPECT_EQ(bulk_in->pending_request_count(), static_cast<size_t>(kReadRequestCount - 1));

  // Buffer a 6th chunk so the second Read() finishes the partial 5th chunk and spans into the 6th.
  std::vector<uint8_t> trailing_chunk = MakePattern(300, 0xD0, 7);
  all_buffered.insert(all_buffered.end(), trailing_chunk.begin(), trailing_chunk.end());
  CompleteRequest(kBulkInAddr, ZX_OK, std::move(trailing_chunk));
  EXPECT_EQ(bulk_in->pending_request_count(), static_cast<size_t>(kReadRequestCount - 2));

  PendingRead read2;
  StartRead(read2);
  RunUntil([&]() { return read2.done; });
  EXPECT_OK(read2.status);
  const std::vector<uint8_t> expected_read2(all_buffered.begin() + kMaxReadBuf, all_buffered.end());
  EXPECT_EQ(read2.data, expected_read2);

  // Now both the 5th and 6th requests are fully consumed and re-queued.
  bulk_in->WaitForTotalQueued(queued_before_read1 + 6);
  EXPECT_EQ(bulk_in->pending_request_count(), static_cast<size_t>(kReadRequestCount));
}

TEST_F(UsbCdcAcmDeviceTest, ReadParksUntilDataArrives) {
  CustomFakeEndpoint* bulk_in = Endpoint(kBulkInAddr);

  PendingRead read;
  StartRead(read);
  SyncBarrierGetInfo();
  EXPECT_FALSE(read.done);

  const std::vector<uint8_t> payload = {0xDE, 0xAD, 0xBE, 0xEF};
  CompleteRequest(kBulkInAddr, ZX_OK, payload);

  RunUntil([&]() { return read.done; });
  EXPECT_OK(read.status);
  EXPECT_EQ(read.data, payload);

  bulk_in->WaitForTotalQueued(kReadRequestCount + 1);
  EXPECT_EQ(bulk_in->pending_request_count(), static_cast<size_t>(kReadRequestCount));
}

TEST_F(UsbCdcAcmDeviceTest, ReadWhileReadPendingReturnsAlreadyBound) {
  CustomFakeEndpoint* bulk_in = Endpoint(kBulkInAddr);

  PendingRead first_read;
  PendingRead second_read;
  StartRead(first_read);
  StartRead(second_read);

  RunUntil([&]() { return second_read.done; });
  EXPECT_STATUS(second_read.status, ZX_ERR_ALREADY_BOUND);
  EXPECT_FALSE(first_read.done);

  const std::vector<uint8_t> payload = {0x42, 0x99};
  CompleteRequest(kBulkInAddr, ZX_OK, payload);
  RunUntil([&]() { return first_read.done; });
  EXPECT_OK(first_read.status);
  EXPECT_EQ(first_read.data, payload);
  bulk_in->WaitForTotalQueued(kReadRequestCount + 1);
}

TEST_F(UsbCdcAcmDeviceTest, ReadZeroLengthCompletionWakesParkedRead) {
  CustomFakeEndpoint* bulk_in = Endpoint(kBulkInAddr);

  PendingRead read;
  StartRead(read);
  SyncBarrierGetInfo();
  EXPECT_FALSE(read.done);

  CompleteRequest(kBulkInAddr, ZX_OK, size_t{0});
  RunUntil([&]() { return read.done; });
  EXPECT_OK(read.status);
  EXPECT_TRUE(read.data.empty());

  bulk_in->WaitForTotalQueued(kReadRequestCount + 1);
  EXPECT_EQ(bulk_in->pending_request_count(), static_cast<size_t>(kReadRequestCount));
}

TEST_F(UsbCdcAcmDeviceTest, ReadTransientErrorFailsPendingReadAndRequeues) {
  CustomFakeEndpoint* bulk_in = Endpoint(kBulkInAddr);

  PendingRead read1;
  StartRead(read1);
  SyncBarrierGetInfo();
  EXPECT_FALSE(read1.done);

  CompleteRequest(kBulkInAddr, ZX_ERR_IO, size_t{0});
  RunUntil([&]() { return read1.done; });
  EXPECT_STATUS(read1.status, ZX_ERR_IO);

  bulk_in->WaitForTotalQueued(kReadRequestCount + 1);
  EXPECT_EQ(bulk_in->pending_request_count(), static_cast<size_t>(kReadRequestCount));

  // Verify subsequent read recovers cleanly.
  PendingRead read2;
  StartRead(read2);
  SyncBarrierGetInfo();
  const std::vector<uint8_t> payload = {0x01, 0x02, 0x03};
  CompleteRequest(kBulkInAddr, ZX_OK, payload);
  RunUntil([&]() { return read2.done; });
  EXPECT_OK(read2.status);
  EXPECT_EQ(read2.data, payload);
  bulk_in->WaitForTotalQueued(kReadRequestCount + 2);
}

TEST_F(UsbCdcAcmDeviceTest, ReadPermanentErrorParksRequest) {
  CustomFakeEndpoint* bulk_in = Endpoint(kBulkInAddr);
  constexpr std::array<zx_status_t, 4> kPermanentErrors = {
      ZX_ERR_INVALID_ARGS,
      ZX_ERR_NOT_SUPPORTED,
      ZX_ERR_BAD_STATE,
      ZX_ERR_INTERNAL,
  };

  size_t expected_pending = kReadRequestCount;
  size_t expected_total = kReadRequestCount;
  for (zx_status_t err : kPermanentErrors) {
    SCOPED_TRACE(zx_status_get_string(err));
    PendingRead failed_read;
    StartRead(failed_read);
    SyncBarrierGetInfo();

    CompleteRequest(kBulkInAddr, err, size_t{0});
    RunUntil([&]() { return failed_read.done; });
    EXPECT_STATUS(failed_read.status, err);
    expected_pending--;

    // Complete a valid request as a FIFO causal barrier on the bulk IN channel: when its re-queue
    // arrives, any erroneous re-queue from the permanent error would already have arrived.
    PendingRead probe_read;
    StartRead(probe_read);
    SyncBarrierGetInfo();
    const std::vector<uint8_t> probe_data = {0xAA};
    CompleteRequest(kBulkInAddr, ZX_OK, probe_data);
    RunUntil([&]() { return probe_read.done; });
    EXPECT_OK(probe_read.status);
    EXPECT_EQ(probe_read.data, probe_data);

    expected_total++;
    bulk_in->WaitForTotalQueued(expected_total);
    EXPECT_EQ(bulk_in->TotalQueuedCount(), expected_total);
    EXPECT_EQ(bulk_in->pending_request_count(), expected_pending);
  }
}

TEST_F(UsbCdcAcmDeviceTest, ReadIoRefusedResetsEndpointAndRequeuesOnSuccess) {
  CustomFakeEndpoint* bulk_in = Endpoint(kBulkInAddr);
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbCdcAcmTestEnvironment& env) { env.fake_usb().TakeControlTransfers(); });

  PendingRead read1;
  StartRead(read1);
  SyncBarrierGetInfo();
  EXPECT_FALSE(read1.done);

  // Deliver kReadRequestCount - 1 separate OnCompletion(ZX_ERR_IO_REFUSED) events while deferring
  // the cancel completion for the final in-flight request. ClearEndpointHalt() and re-queueing
  // must wait until every in-flight read from the stalled generation has drained.
  bulk_in->set_defer_cancel_completions(true);
  driver_test_.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
    auto& ep = env.usb_fidl().fake_endpoint(kBulkInAddr);
    for (int32_t i = 0; i < kReadRequestCount - 1; ++i) {
      ep.RequestComplete(ZX_ERR_IO_REFUSED, size_t{0});
    }
  });
  RunUntil([&]() { return read1.done; });
  EXPECT_STATUS(read1.status, ZX_ERR_IO_REFUSED);

  std::vector<uint8_t> resets;
  std::vector<ControlTransfer> transfers;
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
    resets = env.fake_usb().TakeResetEndpointCalls();
    transfers = env.fake_usb().TakeControlTransfers();
  });
  EXPECT_TRUE(resets.empty());
  EXPECT_TRUE(transfers.empty());
  EXPECT_EQ(bulk_in->TotalQueuedCount(), static_cast<size_t>(kReadRequestCount));
  EXPECT_EQ(bulk_in->DeferredCancelCompletionCount(), 1u);

  // Drain the final request from the stalled generation: ClearEndpointHalt(kBulkInAddr) must run
  // exactly once and re-queue the full read pool.
  driver_test_.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
    env.usb_fidl().fake_endpoint(kBulkInAddr).FlushDeferredCancelCompletions();
  });
  driver_test_.runtime().RunUntilIdle();
  bulk_in->WaitForTotalQueued(2 * kReadRequestCount);
  bulk_in->set_defer_cancel_completions(false);

  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
    resets = env.fake_usb().TakeResetEndpointCalls();
    transfers = env.fake_usb().TakeControlTransfers();
  });
  EXPECT_EQ(resets, (std::vector<uint8_t>{kBulkInAddr}));
  ASSERT_EQ(transfers.size(), 1u);
  EXPECT_FALSE(transfers[0].is_in);
  EXPECT_EQ(transfers[0].request_type, kStandardEndpointOut);
  EXPECT_EQ(transfers[0].request, fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature));
  EXPECT_EQ(transfers[0].value, fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt));
  EXPECT_EQ(transfers[0].index, kBulkInAddr);
  EXPECT_EQ(transfers[0].length, 0u);
  EXPECT_EQ(bulk_in->pending_request_count(), static_cast<size_t>(kReadRequestCount));

  // Also verify kReadRequestCount separate OnCompletion(ZX_ERR_IO_REFUSED) events when
  // ResetEndpoint returns ZX_ERR_NOT_SUPPORTED (e.g. usb-virtual-bus) send a single
  // CLEAR_FEATURE(ENDPOINT_HALT) and re-queue without draining the bulk IN ring.
  driver_test_.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
    env.fake_usb().set_reset_endpoint_status(ZX_ERR_NOT_SUPPORTED);
  });
  PendingRead read2;
  StartRead(read2);
  SyncBarrierGetInfo();
  driver_test_.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
    auto& ep = env.usb_fidl().fake_endpoint(kBulkInAddr);
    for (int32_t i = 0; i < kReadRequestCount; ++i) {
      ep.RequestComplete(ZX_ERR_IO_REFUSED, size_t{0});
    }
  });
  RunUntil([&]() { return read2.done; });
  EXPECT_STATUS(read2.status, ZX_ERR_IO_REFUSED);
  driver_test_.runtime().RunUntilIdle();
  bulk_in->WaitForTotalQueued(3 * kReadRequestCount);

  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
    resets = env.fake_usb().TakeResetEndpointCalls();
    transfers = env.fake_usb().TakeControlTransfers();
  });
  EXPECT_EQ(resets, (std::vector<uint8_t>{kBulkInAddr}));
  ASSERT_EQ(transfers.size(), 1u);
  EXPECT_EQ(transfers[0].request, fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature));
  EXPECT_EQ(transfers[0].index, kBulkInAddr);
  EXPECT_EQ(bulk_in->pending_request_count(), static_cast<size_t>(kReadRequestCount));

  PendingRead read3;
  StartRead(read3);
  SyncBarrierGetInfo();
  const std::vector<uint8_t> payload = {0x42, 0x43};
  CompleteRequest(kBulkInAddr, ZX_OK, payload);
  RunUntil([&]() { return read3.done; });
  EXPECT_OK(read3.status);
  EXPECT_EQ(read3.data, payload);
  driver_test_.runtime().RunUntilIdle();
  bulk_in->WaitForTotalQueued(3 * kReadRequestCount + 1);
}

TEST_F(UsbCdcAcmDeviceTest, ReadIoRefusedParksRequestsWhenResetEndpointFails) {
  CustomFakeEndpoint* bulk_in = Endpoint(kBulkInAddr);
  driver_test_.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
    env.fake_usb().TakeControlTransfers();
    env.fake_usb().set_reset_endpoint_status(ZX_ERR_IO);
  });

  PendingRead read1;
  StartRead(read1);
  SyncBarrierGetInfo();

  CompleteRequest(kBulkInAddr, ZX_ERR_IO_REFUSED, size_t{0});
  RunUntil([&]() { return read1.done; });
  EXPECT_STATUS(read1.status, ZX_ERR_IO_REFUSED);
  SyncBarrierGetInfo();

  std::vector<uint8_t> resets;
  std::vector<ControlTransfer> transfers;
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
    resets = env.fake_usb().TakeResetEndpointCalls();
    transfers = env.fake_usb().TakeControlTransfers();
  });
  EXPECT_EQ(resets, (std::vector<uint8_t>{kBulkInAddr}));
  EXPECT_TRUE(transfers.empty());
  EXPECT_EQ(bulk_in->TotalQueuedCount(), static_cast<size_t>(kReadRequestCount));
  EXPECT_EQ(bulk_in->pending_request_count(), 0u);

  // Subsequent Read() must fail immediately rather than hanging with 0 in-flight reads.
  PendingRead read2;
  StartRead(read2);
  RunUntil([&]() { return read2.done; });
  EXPECT_STATUS(read2.status, ZX_ERR_BAD_STATE);
}

TEST_F(UsbCdcAcmDeviceTest, ReadIoRefusedParksRequestsWhenClearFeatureFails) {
  CustomFakeEndpoint* bulk_in = Endpoint(kBulkInAddr);
  driver_test_.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
    env.fake_usb().TakeControlTransfers();
    env.fake_usb().set_control_out_status(ZX_ERR_IO);
  });

  PendingRead read1;
  StartRead(read1);
  SyncBarrierGetInfo();

  // Defer the final cancel completion so we can park read2 while stall recovery is draining, then
  // verify read2 wakes immediately with ZX_ERR_BAD_STATE when ClearEndpointHalt() fails.
  bulk_in->set_defer_cancel_completions(true);
  CompleteRequest(kBulkInAddr, ZX_ERR_IO_REFUSED, size_t{0});
  RunUntil([&]() { return read1.done; });
  EXPECT_STATUS(read1.status, ZX_ERR_IO_REFUSED);

  PendingRead read2;
  StartRead(read2);
  SyncBarrierGetInfo();
  EXPECT_FALSE(read2.done);

  driver_test_.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
    env.usb_fidl().fake_endpoint(kBulkInAddr).FlushDeferredCancelCompletions();
  });
  RunUntil([&]() { return read2.done; });
  EXPECT_STATUS(read2.status, ZX_ERR_BAD_STATE);
  bulk_in->set_defer_cancel_completions(false);

  std::vector<uint8_t> resets;
  std::vector<ControlTransfer> transfers;
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
    resets = env.fake_usb().TakeResetEndpointCalls();
    transfers = env.fake_usb().TakeControlTransfers();
  });
  EXPECT_EQ(resets, (std::vector<uint8_t>{kBulkInAddr}));
  ASSERT_EQ(transfers.size(), 1u);
  EXPECT_EQ(transfers[0].request, fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature));
  EXPECT_EQ(bulk_in->TotalQueuedCount(), static_cast<size_t>(kReadRequestCount));
  EXPECT_EQ(bulk_in->pending_request_count(), 0u);
}

TEST_F(UsbCdcAcmDeviceTest, ReadIoNotPresentFailsPendingReadAndParksRequest) {
  CustomFakeEndpoint* bulk_in = Endpoint(kBulkInAddr);

  PendingRead read1;
  StartRead(read1);
  SyncBarrierGetInfo();

  CompleteRequest(kBulkInAddr, ZX_ERR_IO_NOT_PRESENT, size_t{0});
  RunUntil([&]() { return read1.done; });
  EXPECT_STATUS(read1.status, ZX_ERR_IO_NOT_PRESENT);

  // Follow-up valid completion acts as a FIFO causal barrier proving the failed request was
  // parked rather than re-queued.
  PendingRead read2;
  StartRead(read2);
  SyncBarrierGetInfo();
  const std::vector<uint8_t> probe = {0x55};
  CompleteRequest(kBulkInAddr, ZX_OK, probe);
  RunUntil([&]() { return read2.done; });
  EXPECT_OK(read2.status);
  EXPECT_EQ(read2.data, probe);

  bulk_in->WaitForTotalQueued(kReadRequestCount + 1);
  EXPECT_EQ(bulk_in->TotalQueuedCount(), static_cast<size_t>(kReadRequestCount + 1));
  EXPECT_EQ(bulk_in->pending_request_count(), static_cast<size_t>(kReadRequestCount - 1));
}

TEST_F(UsbCdcAcmDeviceTest, ReadUnexpectedCancelFailsPendingReadAndParksRequest) {
  CustomFakeEndpoint* bulk_in = Endpoint(kBulkInAddr);

  PendingRead read1;
  StartRead(read1);
  SyncBarrierGetInfo();

  // Without serialimpl::Device::CancelAll(), a ZX_ERR_CANCELED completion is unexpected and must
  // fail the pending Read() and park the request instead of spinning in a re-queue loop.
  CompleteRequest(kBulkInAddr, ZX_ERR_CANCELED, size_t{0});
  RunUntil([&]() { return read1.done; });
  EXPECT_STATUS(read1.status, ZX_ERR_CANCELED);

  PendingRead read2;
  StartRead(read2);
  SyncBarrierGetInfo();
  const std::vector<uint8_t> probe = {0x77};
  CompleteRequest(kBulkInAddr, ZX_OK, probe);
  RunUntil([&]() { return read2.done; });
  EXPECT_OK(read2.status);
  EXPECT_EQ(read2.data, probe);

  bulk_in->WaitForTotalQueued(kReadRequestCount + 1);
  EXPECT_EQ(bulk_in->TotalQueuedCount(), static_cast<size_t>(kReadRequestCount + 1));
  EXPECT_EQ(bulk_in->pending_request_count(), static_cast<size_t>(kReadRequestCount - 1));
}

TEST_F(UsbCdcAcmDeviceTest, CancelAllCancelsPendingReadAndRearmsBulkInForSubsequentRead) {
  CustomFakeEndpoint* bulk_in = Endpoint(kBulkInAddr);
  CustomFakeEndpoint* bulk_out = Endpoint(kBulkOutAddr);
  bulk_in->set_defer_cancel_completions(true);

  PendingRead read1;
  StartRead(read1);
  SyncBarrierGetInfo();
  EXPECT_FALSE(read1.done);

  PendingCancelAll cancel;
  StartCancelAll(cancel);
  RunUntil([&]() { return read1.done && cancel.done; });
  EXPECT_STATUS(read1.status, ZX_ERR_CANCELED);
  EXPECT_OK(cancel.transport_status);
  EXPECT_EQ(bulk_in->CancelAllCount(), 1u);
  EXPECT_EQ(bulk_out->CancelAllCount(), 1u);
  EXPECT_EQ(bulk_in->pending_request_count(), 0u);
  EXPECT_EQ(bulk_in->DeferredCancelCompletionCount(), static_cast<size_t>(kReadRequestCount));

  // Issue a new Read() BEFORE the stale ZX_ERR_CANCELED completions from CancelAll() arrive.
  PendingRead read2;
  StartRead(read2);
  SyncBarrierGetInfo();
  EXPECT_FALSE(read2.done);

  // Flush the stale ZX_ERR_CANCELED completions: all bulk IN requests must be re-armed without
  // failing read2.
  driver_test_.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
    env.usb_fidl().fake_endpoint(kBulkInAddr).FlushDeferredCancelCompletions();
  });
  driver_test_.runtime().RunUntilIdle();
  bulk_in->WaitForPendingRequests(kReadRequestCount);
  EXPECT_EQ(bulk_in->TotalQueuedCount(), static_cast<size_t>(2 * kReadRequestCount));

  SyncBarrierGetInfo();
  EXPECT_FALSE(read2.done);

  bulk_in->set_defer_cancel_completions(false);

  const std::vector<uint8_t> fresh_data = {0xCA, 0xFE, 0xBA, 0xBE};
  CompleteRequest(kBulkInAddr, ZX_OK, fresh_data);
  RunUntil([&]() { return read2.done; });
  EXPECT_OK(read2.status);
  EXPECT_EQ(read2.data, fresh_data);
  bulk_in->WaitForTotalQueued((2 * kReadRequestCount) + 1);
}

TEST_F(UsbCdcAcmDeviceTest, CancelAllFailurePreservesEarlierPendingCancelRearms) {
  CustomFakeEndpoint* bulk_in = Endpoint(kBulkInAddr);
  bulk_in->set_defer_cancel_completions(true);

  PendingRead read1;
  StartRead(read1);
  SyncBarrierGetInfo();
  EXPECT_FALSE(read1.done);

  // First CancelAll() succeeds, leaving kReadRequestCount deferred ZX_ERR_CANCELED completions.
  PendingCancelAll cancel1;
  StartCancelAll(cancel1);
  RunUntil([&]() { return read1.done && cancel1.done; });
  EXPECT_STATUS(read1.status, ZX_ERR_CANCELED);
  EXPECT_OK(cancel1.transport_status);
  EXPECT_EQ(bulk_in->DeferredCancelCompletionCount(), static_cast<size_t>(kReadRequestCount));

  // Second CancelAll() fails before those deferred completions arrive: it must not clear the
  // pending rearm budget belonging to cancel1.
  bulk_in->set_cancel_all_error(ZX_ERR_TIMED_OUT, /*clear_requests=*/false);
  PendingCancelAll cancel2;
  StartCancelAll(cancel2);
  RunUntil([&]() { return cancel2.done; });
  EXPECT_OK(cancel2.transport_status);
  bulk_in->set_cancel_all_error(std::nullopt);

  PendingRead read2;
  StartRead(read2);
  SyncBarrierGetInfo();
  EXPECT_FALSE(read2.done);

  driver_test_.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
    env.usb_fidl().fake_endpoint(kBulkInAddr).FlushDeferredCancelCompletions();
  });
  driver_test_.runtime().RunUntilIdle();
  bulk_in->WaitForPendingRequests(kReadRequestCount);
  EXPECT_EQ(bulk_in->TotalQueuedCount(), static_cast<size_t>(2 * kReadRequestCount));
  EXPECT_FALSE(read2.done);

  bulk_in->set_defer_cancel_completions(false);

  const std::vector<uint8_t> fresh_data = {0x12, 0x34, 0x56};
  CompleteRequest(kBulkInAddr, ZX_OK, fresh_data);
  RunUntil([&]() { return read2.done; });
  EXPECT_OK(read2.status);
  EXPECT_EQ(read2.data, fresh_data);
}

TEST_F(UsbCdcAcmDeviceTest, CancelAllDefersReplyUntilPendingWriteDrainsAndAllowsNextWrite) {
  CustomFakeEndpoint* bulk_in = Endpoint(kBulkInAddr);
  CustomFakeEndpoint* bulk_out = Endpoint(kBulkOutAddr);
  bulk_out->set_defer_cancel_completions(true);

  std::vector<uint8_t> write_data = MakePattern(size_t{3} * kUsbBufferSize, 0x12, 3);
  PendingWrite write1;
  std::vector<std::string> completion_order;
  StartWrite(write_data, write1, &completion_order, "write");
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(3);

  PendingCancelAll cancel;
  StartCancelAll(cancel, &completion_order, "cancel_all");
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForCancelAll(1);
  bulk_in->WaitForCancelAll(1);
  bulk_in->WaitForPendingRequests(kReadRequestCount);

  // Neither CancelAll nor Write may complete while canceled OUT requests are still draining.
  SyncBarrierGetInfo();
  EXPECT_FALSE(cancel.done);
  EXPECT_FALSE(write1.done);
  EXPECT_EQ(bulk_out->DeferredCancelCompletionCount(), 3u);

  // Drain 2 of the 3 canceled OUT requests: both must remain pending.
  driver_test_.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
    env.usb_fidl().fake_endpoint(kBulkOutAddr).FlushDeferredCancelCompletions(2);
  });
  driver_test_.runtime().RunUntilIdle();
  SyncBarrierGetInfo();
  EXPECT_FALSE(cancel.done);
  EXPECT_FALSE(write1.done);

  // Drain the final canceled OUT request: Write fails with CANCELED before CancelAll replies
  // (preserving the FIFO cancellation barrier).
  driver_test_.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
    env.usb_fidl().fake_endpoint(kBulkOutAddr).FlushDeferredCancelCompletions();
  });
  RunUntil([&]() { return cancel.done && write1.done; });
  EXPECT_OK(cancel.transport_status);
  EXPECT_STATUS(write1.status, ZX_ERR_CANCELED);
  EXPECT_EQ(completion_order, (std::vector<std::string>{"write", "cancel_all"}));

  bulk_out->set_defer_cancel_completions(false);

  // Verify the next write succeeds cleanly with the full request pool intact.
  VerifyFullWritePoolHealthy();
}

TEST_F(UsbCdcAcmDeviceTest, DuplicateCancelAllWhileWritePendingCompletesTogetherOnDrain) {
  CustomFakeEndpoint* bulk_out = Endpoint(kBulkOutAddr);
  bulk_out->set_defer_cancel_completions(true);

  std::vector<uint8_t> write_data = MakePattern(kUsbBufferSize, 0x34, 1);
  PendingWrite write1;
  StartWrite(write_data, write1);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(1);

  PendingCancelAll cancel1;
  StartCancelAll(cancel1);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForCancelAll(1);
  SyncBarrierGetInfo();
  EXPECT_FALSE(cancel1.done);
  EXPECT_FALSE(write1.done);

  // Second CancelAll while the first is still draining must defer cleanly alongside the first
  // without issuing a duplicate bulk OUT CancelAll or closing the driver-transport channel.
  PendingCancelAll cancel2;
  StartCancelAll(cancel2);
  driver_test_.runtime().RunUntilIdle();
  SyncBarrierGetInfo();
  EXPECT_FALSE(cancel1.done);
  EXPECT_FALSE(cancel2.done);
  EXPECT_FALSE(write1.done);
  EXPECT_FALSE(client_event_handler_.unbind_info().has_value());
  EXPECT_EQ(bulk_out->CancelAllCount(), 1u);

  // Drain the deferred bulk OUT completion: both CancelAll calls and the canceled Write complete.
  driver_test_.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
    env.usb_fidl().fake_endpoint(kBulkOutAddr).FlushDeferredCancelCompletions();
  });
  RunUntil([&]() { return cancel1.done && cancel2.done && write1.done; });
  EXPECT_OK(cancel1.transport_status);
  EXPECT_OK(cancel2.transport_status);
  EXPECT_STATUS(write1.status, ZX_ERR_CANCELED);
  EXPECT_FALSE(client_event_handler_.unbind_info().has_value());

  bulk_out->set_defer_cancel_completions(false);
  VerifyFullWritePoolHealthy();
}

TEST_F(UsbCdcAcmDeviceTest, CancelAllWithTerminalCancelEndpointFailureAbortsWriteAndResetsRearms) {
  CustomFakeEndpoint* bulk_in = Endpoint(kBulkInAddr);
  CustomFakeEndpoint* bulk_out = Endpoint(kBulkOutAddr);

  std::vector<uint8_t> write_data = MakePattern(size_t{2} * kUsbBufferSize, 0x45, 3);
  PendingWrite write;
  std::vector<std::string> completion_order;
  StartWrite(write_data, write, &completion_order, "write");
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(2);

  // Keep bulk IN requests queued while returning an error from CancelAll so we can later deliver
  // an unexpected ZX_ERR_CANCELED completion and verify pending_cancel_rearms_ was reset to 0.
  bulk_in->set_cancel_all_error(ZX_ERR_IO_NOT_PRESENT, /*clear_requests=*/false);
  bulk_out->set_cancel_all_error(ZX_ERR_IO_NOT_PRESENT, /*clear_requests=*/true);

  PendingCancelAll cancel;
  StartCancelAll(cancel, &completion_order, "cancel_all");
  RunUntil([&]() { return write.done && cancel.done; });
  EXPECT_STATUS(write.status, ZX_ERR_CANCELED);
  EXPECT_OK(cancel.transport_status);
  EXPECT_EQ(completion_order, (std::vector<std::string>{"write", "cancel_all"}));
  EXPECT_EQ(bulk_in->CancelAllCount(), 1u);
  EXPECT_EQ(bulk_out->CancelAllCount(), 1u);
  EXPECT_EQ(bulk_out->pending_request_count(), 0u);

  // Clear injected CancelAll errors so subsequent teardown cancels cleanly.
  bulk_in->set_cancel_all_error(std::nullopt);
  bulk_out->set_cancel_all_error(std::nullopt);

  // Because bulk IN CancelAll failed, pending_cancel_rearms_ must have been reset to 0: a
  // subsequent ZX_ERR_CANCELED on bulk IN must fail a parked Read() and park the request rather
  // than being treated as an expected CancelAll rearm.
  PendingRead read1;
  StartRead(read1);
  SyncBarrierGetInfo();
  EXPECT_FALSE(read1.done);

  CompleteRequest(kBulkInAddr, ZX_ERR_CANCELED, size_t{0});
  RunUntil([&]() { return read1.done; });
  EXPECT_STATUS(read1.status, ZX_ERR_CANCELED);

  // FIFO causal barrier confirming the canceled bulk IN request was parked and not re-queued.
  PendingRead read2;
  StartRead(read2);
  SyncBarrierGetInfo();
  const std::vector<uint8_t> probe = {0xAB, 0xCD};
  CompleteRequest(kBulkInAddr, ZX_OK, probe);
  RunUntil([&]() { return read2.done; });
  EXPECT_OK(read2.status);
  EXPECT_EQ(read2.data, probe);

  bulk_in->WaitForTotalQueued(kReadRequestCount + 1);
  EXPECT_EQ(bulk_in->TotalQueuedCount(), static_cast<size_t>(kReadRequestCount + 1));
  EXPECT_EQ(bulk_in->pending_request_count(), static_cast<size_t>(kReadRequestCount - 1));

  // Also verify non-terminal bulk IN CancelAll failure (e.g. ZX_ERR_TIMED_OUT) resets
  // pending_cancel_rearms_ to 0 rather than treating a subsequent ZX_ERR_CANCELED as a rearm.
  bulk_in->set_cancel_all_error(ZX_ERR_TIMED_OUT, /*clear_requests=*/false);
  PendingCancelAll cancel_timed_out;
  StartCancelAll(cancel_timed_out);
  RunUntil([&]() { return cancel_timed_out.done; });
  EXPECT_OK(cancel_timed_out.transport_status);
  bulk_in->set_cancel_all_error(std::nullopt);

  PendingRead read3;
  StartRead(read3);
  SyncBarrierGetInfo();
  CompleteRequest(kBulkInAddr, ZX_ERR_CANCELED, size_t{0});
  RunUntil([&]() { return read3.done; });
  EXPECT_STATUS(read3.status, ZX_ERR_CANCELED);
  EXPECT_EQ(bulk_in->TotalQueuedCount(), static_cast<size_t>(kReadRequestCount + 1));
  EXPECT_EQ(bulk_in->pending_request_count(), static_cast<size_t>(kReadRequestCount - 2));
}

TEST_F(UsbCdcAcmDeviceTest, WriteCompleteErrorWithTerminalCancelAllFailureCompletesImmediately) {
  CustomFakeEndpoint* bulk_out = Endpoint(kBulkOutAddr);

  std::vector<uint8_t> write_data = MakePattern(size_t{3} * kUsbBufferSize, 0x67, 5);
  PendingWrite write;
  StartWrite(write_data, write);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(3);

  // Fail the follow-up bulk OUT CancelAll triggered by WriteComplete with ZX_ERR_IO_NOT_PRESENT:
  // Write() must complete immediately with the original ZX_ERR_IO error instead of hanging.
  bulk_out->set_cancel_all_error(ZX_ERR_IO_NOT_PRESENT, /*clear_requests=*/true);
  CompleteRequest(kBulkOutAddr, ZX_ERR_IO, size_t{0});

  RunUntil([&]() { return write.done; });
  EXPECT_STATUS(write.status, ZX_ERR_IO);
  EXPECT_EQ(bulk_out->CancelAllCount(), 1u);
  EXPECT_EQ(bulk_out->pending_request_count(), 0u);

  bulk_out->set_cancel_all_error(std::nullopt);

  // Verify write_context_ was cleared and a subsequent write succeeds using the returned request.
  std::vector<uint8_t> follow_up = MakePattern(64, 0x89, 1);
  PendingWrite write2;
  StartWrite(follow_up, write2);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(1);
  zx::result<std::vector<uint8_t>> chunk = bulk_out->ReadPendingRequestDataAt(0);
  ASSERT_OK(chunk.status_value());
  EXPECT_EQ(*chunk, follow_up);
  CompleteRequest(kBulkOutAddr, ZX_OK, follow_up.size());
  RunUntil([&]() { return write2.done; });
  EXPECT_OK(write2.status);
}

TEST_F(UsbCdcAcmDeviceTest,
       WriteIoRefusedWithCancelAllFailureWaitsForDrainBeforeClearEndpointHalt) {
  CustomFakeEndpoint* bulk_out = Endpoint(kBulkOutAddr);
  driver_test_.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
    env.fake_usb().TakeControlTransfers();
    env.fake_usb().set_reset_endpoint_status(ZX_OK);
  });

  // 1. Non-terminal CancelAll failure (e.g. ZX_ERR_IO): keep write_context_ active and defer
  // ClearEndpointHalt(kBulkOutAddr) until all remaining in-flight OUT requests drain.
  std::vector<uint8_t> write_data = MakePattern(size_t{3} * kUsbBufferSize, 0x71, 7);
  PendingWrite write1;
  StartWrite(write_data, write1);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(3);

  bulk_out->set_cancel_all_error(ZX_ERR_IO, /*clear_requests=*/false);
  CompleteRequest(kBulkOutAddr, ZX_ERR_IO_REFUSED, size_t{0});

  EXPECT_FALSE(write1.done);
  EXPECT_EQ(bulk_out->CancelAllCount(), 1u);
  EXPECT_EQ(bulk_out->pending_request_count(), 2u);

  std::vector<uint8_t> resets;
  std::vector<ControlTransfer> transfers;
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
    resets = env.fake_usb().TakeResetEndpointCalls();
    transfers = env.fake_usb().TakeControlTransfers();
  });
  EXPECT_TRUE(resets.empty());
  EXPECT_TRUE(transfers.empty());

  CompleteRequest(kBulkOutAddr, ZX_ERR_IO_REFUSED, size_t{0});
  CompleteRequest(kBulkOutAddr, ZX_ERR_IO_REFUSED, size_t{0});
  RunUntil([&]() { return write1.done; });
  EXPECT_STATUS(write1.status, ZX_ERR_IO_REFUSED);
  EXPECT_EQ(bulk_out->CancelAllCount(), 1u);
  EXPECT_EQ(bulk_out->pending_request_count(), 0u);

  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
    resets = env.fake_usb().TakeResetEndpointCalls();
    transfers = env.fake_usb().TakeControlTransfers();
  });
  EXPECT_EQ(resets, (std::vector<uint8_t>{kBulkOutAddr}));
  ASSERT_EQ(transfers.size(), 1u);
  EXPECT_EQ(transfers[0].request, fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature));
  EXPECT_EQ(transfers[0].index, kBulkOutAddr);

  // 2. Terminal CancelAll failure leaving un-drained stale OUT requests: complete Write()
  // immediately, reject subsequent writes with ZX_ERR_SHOULD_WAIT, and defer
  // ClearEndpointHalt(kBulkOutAddr) until the stale request finishes draining.
  std::vector<uint8_t> write2_data = MakePattern(size_t{2} * kUsbBufferSize, 0x82, 5);
  PendingWrite write2;
  StartWrite(write2_data, write2);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(2);

  bulk_out->set_cancel_all_error(ZX_ERR_BAD_STATE, /*clear_requests=*/false);
  CompleteRequest(kBulkOutAddr, ZX_ERR_IO_REFUSED, size_t{0});
  RunUntil([&]() { return write2.done; });
  EXPECT_STATUS(write2.status, ZX_ERR_IO_REFUSED);
  EXPECT_EQ(bulk_out->pending_request_count(), 1u);

  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
    resets = env.fake_usb().TakeResetEndpointCalls();
    transfers = env.fake_usb().TakeControlTransfers();
  });
  EXPECT_TRUE(resets.empty());
  EXPECT_TRUE(transfers.empty());

  PendingWrite gated_write;
  std::vector<uint8_t> probe = {0x11, 0x22};
  StartWrite(probe, gated_write);
  RunUntil([&]() { return gated_write.done; });
  EXPECT_STATUS(gated_write.status, ZX_ERR_SHOULD_WAIT);

  CompleteRequest(kBulkOutAddr, ZX_ERR_CANCELED, size_t{0});
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
    resets = env.fake_usb().TakeResetEndpointCalls();
    transfers = env.fake_usb().TakeControlTransfers();
  });
  EXPECT_EQ(resets, (std::vector<uint8_t>{kBulkOutAddr}));
  ASSERT_EQ(transfers.size(), 1u);
  EXPECT_EQ(transfers[0].request, fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature));
  EXPECT_EQ(transfers[0].index, kBulkOutAddr);

  bulk_out->set_cancel_all_error(std::nullopt);
  PendingWrite write3;
  StartWrite(probe, write3);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(1);
  CompleteRequest(kBulkOutAddr, ZX_OK, probe.size());
  RunUntil([&]() { return write3.done; });
  EXPECT_OK(write3.status);

  // 3. CancelAll() moves active VMO IDs to stale_out_vmo_ids_ before ZX_ERR_IO_REFUSED is seen;
  // when a drained stale request later completes with ZX_ERR_IO_REFUSED, defer ClearEndpointHalt
  // until all stale requests drain and then clear the halt once.
  PendingWrite write4;
  StartWrite(write2_data, write4);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(2);

  bulk_out->set_cancel_all_error(ZX_ERR_IO_NOT_PRESENT, /*clear_requests=*/false);
  PendingCancelAll cancel;
  StartCancelAll(cancel);
  RunUntil([&]() { return write4.done && cancel.done; });
  EXPECT_STATUS(write4.status, ZX_ERR_CANCELED);
  EXPECT_OK(cancel.transport_status);
  EXPECT_EQ(bulk_out->pending_request_count(), 2u);

  bulk_out->set_cancel_all_error(std::nullopt);
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
    resets = env.fake_usb().TakeResetEndpointCalls();
    transfers = env.fake_usb().TakeControlTransfers();
  });
  EXPECT_TRUE(resets.empty());
  EXPECT_TRUE(transfers.empty());

  CompleteRequest(kBulkOutAddr, ZX_ERR_IO_REFUSED, size_t{0});
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
    resets = env.fake_usb().TakeResetEndpointCalls();
    transfers = env.fake_usb().TakeControlTransfers();
  });
  EXPECT_TRUE(resets.empty());
  EXPECT_TRUE(transfers.empty());

  CompleteRequest(kBulkOutAddr, ZX_ERR_CANCELED, size_t{0});
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
    resets = env.fake_usb().TakeResetEndpointCalls();
    transfers = env.fake_usb().TakeControlTransfers();
  });
  EXPECT_EQ(resets, (std::vector<uint8_t>{kBulkOutAddr}));
  ASSERT_EQ(transfers.size(), 1u);
  EXPECT_EQ(transfers[0].request, fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature));
  EXPECT_EQ(transfers[0].index, kBulkOutAddr);
}

TEST_F(UsbCdcAcmDeviceTest, CancelAllTerminalFailureIgnoresStaleCompletionsOnSubsequentWrite) {
  CustomFakeEndpoint* bulk_out = Endpoint(kBulkOutAddr);

  std::vector<uint8_t> write1_data = MakePattern(size_t{2} * kUsbBufferSize, 0x71, 1);
  PendingWrite write1;
  StartWrite(write1_data, write1);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(2);

  // Return ZX_ERR_IO_NOT_PRESENT from bulk OUT CancelAll while keeping write1's 2 requests queued
  // so their late completions arrive after a subsequent Write() has started.
  bulk_out->set_cancel_all_error(ZX_ERR_IO_NOT_PRESENT, /*clear_requests=*/false);
  PendingCancelAll cancel;
  StartCancelAll(cancel);
  RunUntil([&]() { return write1.done && cancel.done; });
  EXPECT_STATUS(write1.status, ZX_ERR_CANCELED);
  EXPECT_OK(cancel.transport_status);
  EXPECT_EQ(bulk_out->pending_request_count(), 2u);

  bulk_out->set_cancel_all_error(std::nullopt);

  std::vector<uint8_t> write2_data = MakePattern(kUsbBufferSize, 0x82, 3);
  PendingWrite write2;
  StartWrite(write2_data, write2);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(3);

  // Deliver the 2 stale completions from write1 first: write2 must remain pending.
  CompleteBatch(kBulkOutAddr,
                {
                    BatchCompletionSpec{.status = ZX_ERR_CANCELED, .actual_or_data = size_t{0}},
                    BatchCompletionSpec{.status = ZX_ERR_CANCELED, .actual_or_data = size_t{0}},
                });
  SyncBarrierGetInfo();
  EXPECT_FALSE(write2.done);
  EXPECT_EQ(bulk_out->pending_request_count(), 1u);

  // Completing write2's own request completes write2 with ZX_OK.
  CompleteRequest(kBulkOutAddr, ZX_OK, kUsbBufferSize);
  RunUntil([&]() { return write2.done; });
  EXPECT_OK(write2.status);
  VerifyFullWritePoolHealthy();
}

TEST_F(UsbCdcAcmDeviceTest, CancelAllNonTerminalCancelFailureExhaustsAndRecoversPool) {
  CustomFakeEndpoint* bulk_out = Endpoint(kBulkOutAddr);

  // Queue all kWriteRequestCount requests and fail CancelAll with ZX_ERR_IO without draining.
  std::vector<uint8_t> write1_data =
      MakePattern(static_cast<size_t>(kWriteRequestCount) * kUsbBufferSize, 0x73, 1);
  PendingWrite write1;
  StartWrite(write1_data, write1);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(kWriteRequestCount);

  bulk_out->set_cancel_all_error(ZX_ERR_IO, /*clear_requests=*/false);
  PendingCancelAll cancel;
  StartCancelAll(cancel);
  RunUntil([&]() { return write1.done && cancel.done; });
  EXPECT_STATUS(write1.status, ZX_ERR_CANCELED);
  EXPECT_OK(cancel.transport_status);
  EXPECT_EQ(bulk_out->pending_request_count(), static_cast<size_t>(kWriteRequestCount));

  bulk_out->set_cancel_all_error(std::nullopt);

  // With all 8 requests held in stale_out_vmo_ids_, a follow-up Write() must report
  // ZX_ERR_SHOULD_WAIT until the stale completions return requests to the pool.
  std::vector<uint8_t> write2_data = MakePattern(64, 0x84, 1);
  PendingWrite write2;
  StartWrite(write2_data, write2);
  RunUntil([&]() { return write2.done; });
  EXPECT_STATUS(write2.status, ZX_ERR_SHOULD_WAIT);

  std::vector<BatchCompletionSpec> stale_specs(
      kWriteRequestCount,
      BatchCompletionSpec{.status = ZX_ERR_CANCELED, .actual_or_data = size_t{0}});
  CompleteBatch(kBulkOutAddr, std::move(stale_specs));
  SyncBarrierGetInfo();
  EXPECT_EQ(bulk_out->pending_request_count(), 0u);

  VerifyFullWritePoolHealthy();
}

TEST_F(UsbCdcAcmDeviceTest, CancelAllNonTerminalCancelFailurePartialPoolGatesWritesUntilDrain) {
  CustomFakeEndpoint* bulk_out = Endpoint(kBulkOutAddr);
  driver_test_.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
    env.fake_usb().TakeControlTransfers();
    env.fake_usb().set_reset_endpoint_status(ZX_OK);
  });

  // Queue a partial-pool write (2 < kWriteRequestCount) and fail CancelAll with ZX_ERR_IO
  // without draining: subsequent writes must still be gated with ZX_ERR_SHOULD_WAIT until the
  // stale OUT requests drain, and a stale ZX_ERR_IO_REFUSED triggers ClearEndpointHalt().
  std::vector<uint8_t> write1_data = MakePattern(size_t{2} * kUsbBufferSize, 0x75, 3);
  PendingWrite write1;
  StartWrite(write1_data, write1);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(2);

  bulk_out->set_cancel_all_error(ZX_ERR_IO, /*clear_requests=*/false);
  PendingCancelAll cancel;
  StartCancelAll(cancel);
  RunUntil([&]() { return write1.done && cancel.done; });
  EXPECT_STATUS(write1.status, ZX_ERR_CANCELED);
  EXPECT_OK(cancel.transport_status);
  EXPECT_EQ(bulk_out->pending_request_count(), 2u);
  bulk_out->set_cancel_all_error(std::nullopt);

  std::vector<uint8_t> write2_data = MakePattern(64, 0x86, 1);
  PendingWrite write2;
  StartWrite(write2_data, write2);
  RunUntil([&]() { return write2.done; });
  EXPECT_STATUS(write2.status, ZX_ERR_SHOULD_WAIT);

  CompleteRequest(kBulkOutAddr, ZX_ERR_IO_REFUSED, size_t{0});
  std::vector<uint8_t> resets;
  std::vector<ControlTransfer> transfers;
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
    resets = env.fake_usb().TakeResetEndpointCalls();
    transfers = env.fake_usb().TakeControlTransfers();
  });
  EXPECT_TRUE(resets.empty());
  EXPECT_TRUE(transfers.empty());

  PendingWrite write3;
  StartWrite(write2_data, write3);
  RunUntil([&]() { return write3.done; });
  EXPECT_STATUS(write3.status, ZX_ERR_SHOULD_WAIT);

  CompleteRequest(kBulkOutAddr, ZX_ERR_CANCELED, size_t{0});
  EXPECT_EQ(bulk_out->pending_request_count(), 0u);
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
    resets = env.fake_usb().TakeResetEndpointCalls();
    transfers = env.fake_usb().TakeControlTransfers();
  });
  EXPECT_EQ(resets, (std::vector<uint8_t>{kBulkOutAddr}));
  ASSERT_EQ(transfers.size(), 1u);
  EXPECT_EQ(transfers[0].request, fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature));
  EXPECT_EQ(transfers[0].index, kBulkOutAddr);

  VerifyFullWritePoolHealthy();

  // Also verify a malformed stale completion carrying a tracked VMO ID (e.g. duplicate_region)
  // erases that ID from stale_out_vmo_ids_, triggers deferred ClearEndpointHalt, and unblocks
  // subsequent writes.
  std::vector<uint8_t> write4_data = MakePattern(64, 0x91, 1);
  PendingWrite write4;
  StartWrite(write4_data, write4);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(1);

  bulk_out->set_cancel_all_error(ZX_ERR_IO, /*clear_requests=*/false);
  PendingCancelAll cancel2;
  StartCancelAll(cancel2);
  RunUntil([&]() { return write4.done && cancel2.done; });
  EXPECT_STATUS(write4.status, ZX_ERR_CANCELED);
  EXPECT_OK(cancel2.transport_status);
  bulk_out->set_cancel_all_error(std::nullopt);

  driver_test_.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
    env.fake_usb().TakeResetEndpointCalls();
    env.fake_usb().TakeControlTransfers();
  });
  CompleteBatch(kBulkOutAddr, {BatchCompletionSpec{
                                  .status = ZX_ERR_IO_REFUSED,
                                  .actual_or_data = size_t{0},
                                  .duplicate_region = true,
                              }});
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
    resets = env.fake_usb().TakeResetEndpointCalls();
    transfers = env.fake_usb().TakeControlTransfers();
  });
  EXPECT_EQ(resets, (std::vector<uint8_t>{kBulkOutAddr}));
  ASSERT_EQ(transfers.size(), 1u);
  EXPECT_EQ(transfers[0].request, fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature));
  EXPECT_EQ(transfers[0].index, kBulkOutAddr);

  PendingWrite write5;
  StartWrite(write4_data, write5);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(1);
  CompleteRequest(kBulkOutAddr, ZX_OK, write4_data.size());
  RunUntil([&]() { return write5.done; });
  EXPECT_OK(write5.status);
}

TEST_F(UsbCdcAcmDeviceTest, ReadBatchWhileParkedWakesReadAndBuffersTrailingChunks) {
  CustomFakeEndpoint* bulk_in = Endpoint(kBulkInAddr);

  PendingRead read1;
  StartRead(read1);
  SyncBarrierGetInfo();
  EXPECT_FALSE(read1.done);

  const std::vector<uint8_t> chunk1 = {0x11, 0x22, 0x33};
  const std::vector<uint8_t> chunk2 = {0x44, 0x55};
  CompleteBatch(kBulkInAddr, {
                                 BatchCompletionSpec{.status = ZX_OK, .actual_or_data = chunk1},
                                 BatchCompletionSpec{.status = ZX_OK, .actual_or_data = chunk2},
                             });
  RunUntil([&]() { return read1.done; });
  EXPECT_OK(read1.status);
  EXPECT_EQ(read1.data, chunk1);

  PendingRead read2;
  StartRead(read2);
  RunUntil([&]() { return read2.done; });
  EXPECT_OK(read2.status);
  EXPECT_EQ(read2.data, chunk2);
  bulk_in->WaitForTotalQueued(kReadRequestCount + 2);
}

TEST_F(UsbCdcAcmDeviceTest, ReadDrainedByMalformedCompletionsFailsParkedAndNextRead) {
  PendingRead read1;
  StartRead(read1);
  SyncBarrierGetInfo();
  EXPECT_FALSE(read1.done);

  // Drain all kReadRequestCount bulk IN requests via malformed completions while read1 is parked.
  std::vector<BatchCompletionSpec> malformed_specs(
      kReadRequestCount,
      BatchCompletionSpec{
          .status = ZX_OK, .actual_or_data = size_t{16}, .override_vmo_id = 0xDEADBEEFu});
  CompleteBatch(kBulkInAddr, std::move(malformed_specs));
  RunUntil([&]() { return read1.done; });
  EXPECT_STATUS(read1.status, ZX_ERR_BAD_STATE);

  PendingRead read2;
  StartRead(read2);
  RunUntil([&]() { return read2.done; });
  EXPECT_STATUS(read2.status, ZX_ERR_BAD_STATE);
}

TEST_F(UsbCdcAcmDeviceTest, ReadIoRefusedWithCancelFailureStillRecoversViaClearEndpointHalt) {
  CustomFakeEndpoint* bulk_in = Endpoint(kBulkInAddr);
  driver_test_.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
    env.fake_usb().TakeControlTransfers();
    env.fake_usb().set_reset_endpoint_status(ZX_OK);
  });

  PendingRead read1;
  StartRead(read1);
  SyncBarrierGetInfo();

  bulk_in->set_cancel_all_error(ZX_ERR_IO, /*clear_requests=*/false);
  CompleteRequest(kBulkInAddr, ZX_ERR_IO_REFUSED, size_t{0});
  RunUntil([&]() { return read1.done; });
  EXPECT_STATUS(read1.status, ZX_ERR_IO_REFUSED);
  SyncBarrierGetInfo();

  std::vector<uint8_t> resets;
  std::vector<ControlTransfer> transfers;
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
    resets = env.fake_usb().TakeResetEndpointCalls();
    transfers = env.fake_usb().TakeControlTransfers();
  });
  EXPECT_TRUE(resets.empty());
  EXPECT_TRUE(transfers.empty());
  EXPECT_EQ(bulk_in->CancelAllCount(), 1u);
  EXPECT_EQ(bulk_in->TotalQueuedCount(), static_cast<size_t>(kReadRequestCount));

  // Drain the remaining stalled requests: ClearEndpointHalt(kBulkInAddr) runs once after all
  // in-flight reads settle and re-queues the full read pool without re-issuing CancelAll().
  driver_test_.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
    auto& ep = env.usb_fidl().fake_endpoint(kBulkInAddr);
    for (int32_t i = 0; i < kReadRequestCount - 1; ++i) {
      ep.RequestComplete(ZX_ERR_IO_REFUSED, size_t{0});
    }
  });
  driver_test_.runtime().RunUntilIdle();
  bulk_in->WaitForTotalQueued(2 * kReadRequestCount);

  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
    resets = env.fake_usb().TakeResetEndpointCalls();
    transfers = env.fake_usb().TakeControlTransfers();
  });
  EXPECT_EQ(bulk_in->CancelAllCount(), 1u);
  EXPECT_EQ(resets, (std::vector<uint8_t>{kBulkInAddr}));
  ASSERT_EQ(transfers.size(), 1u);
  EXPECT_EQ(transfers[0].request, fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature));
  EXPECT_EQ(transfers[0].index, kBulkInAddr);
  EXPECT_EQ(bulk_in->pending_request_count(), static_cast<size_t>(kReadRequestCount));
  bulk_in->set_cancel_all_error(std::nullopt);
}

TEST_F(UsbCdcAcmDeviceTest, MalformedCompletionsHandledSafely) {
  CustomFakeEndpoint* bulk_in = Endpoint(kBulkInAddr);
  CustomFakeEndpoint* bulk_out = Endpoint(kBulkOutAddr);

  // --- Bulk IN malformed completions ---
  PendingRead parked_read;
  StartRead(parked_read);
  SyncBarrierGetInfo();

  // 1. Missing request payload.
  driver_test_.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
    env.usb_fidl().fake_endpoint(kBulkInAddr).SendCompletionWithoutRequest(ZX_OK, 16);
  });
  driver_test_.runtime().RunUntilIdle();

  // 2. Empty data, unset data, multi-region (data.size() == 2), unknown vmo_id.
  CompleteBatch(
      kBulkInAddr,
      {
          BatchCompletionSpec{
              .status = ZX_OK, .actual_or_data = size_t{16}, .clear_request_data = true},
          BatchCompletionSpec{
              .status = ZX_OK, .actual_or_data = size_t{16}, .unset_request_data = true},
          BatchCompletionSpec{
              .status = ZX_OK, .actual_or_data = size_t{16}, .duplicate_region = true},
          BatchCompletionSpec{
              .status = ZX_OK, .actual_or_data = size_t{16}, .override_vmo_id = 0xDEADBEEFu},
      });
  SyncBarrierGetInfo();
  EXPECT_FALSE(parked_read.done);
  EXPECT_EQ(bulk_in->pending_request_count(), static_cast<size_t>(kReadRequestCount - 4));

  // 3. Out-of-range transfer_size (> kUsbBufferSize): fails parked read with ZX_ERR_OUT_OF_RANGE
  //    and re-queues the structurally valid request with offset reset to 0.
  const size_t in_queued_before_oor = bulk_in->TotalQueuedCount();
  CompleteBatch(kBulkInAddr, {BatchCompletionSpec{.status = ZX_OK,
                                                  .actual_or_data = size_t{16},
                                                  .override_transfer_size = kUsbBufferSize + 1}});
  RunUntil([&]() { return parked_read.done; });
  EXPECT_STATUS(parked_read.status, ZX_ERR_OUT_OF_RANGE);
  bulk_in->WaitForTotalQueued(in_queued_before_oor + 1);

  // 4. Out-of-range region.offset (> mapped.size): fails parked read with ZX_ERR_OUT_OF_RANGE and
  //    re-queues with offset reset to 0.
  PendingRead oor_offset_read;
  StartRead(oor_offset_read);
  SyncBarrierGetInfo();
  CompleteBatch(kBulkInAddr, {BatchCompletionSpec{.status = ZX_OK,
                                                  .actual_or_data = size_t{16},
                                                  .override_region_offset = kUsbBufferSize + 64}});
  RunUntil([&]() { return oor_offset_read.done; });
  EXPECT_STATUS(oor_offset_read.status, ZX_ERR_OUT_OF_RANGE);
  bulk_in->WaitForTotalQueued(in_queued_before_oor + 2);

  // 5. region.offset + transfer_size > mapped.size (offset near end of buffer).
  PendingRead oor_span_read;
  StartRead(oor_span_read);
  SyncBarrierGetInfo();
  CompleteBatch(kBulkInAddr, {BatchCompletionSpec{.status = ZX_OK,
                                                  .actual_or_data = size_t{16},
                                                  .override_transfer_size = size_t{16},
                                                  .override_region_offset = kUsbBufferSize - 8}});
  RunUntil([&]() { return oor_span_read.done; });
  EXPECT_STATUS(oor_span_read.status, ZX_ERR_OUT_OF_RANGE);
  bulk_in->WaitForTotalQueued(in_queued_before_oor + 3);

  // Verify the remaining valid bulk IN requests still deliver data cleanly.
  PendingRead good_read;
  StartRead(good_read);
  SyncBarrierGetInfo();
  const std::vector<uint8_t> good_rx = {0x9A, 0xBC, 0xDE};
  CompleteRequest(kBulkInAddr, ZX_OK, good_rx);
  RunUntil([&]() { return good_read.done; });
  EXPECT_OK(good_read.status);
  EXPECT_EQ(good_read.data, good_rx);

  // --- Bulk OUT malformed completions ---
  // 1. Missing request while Write() is pending must fail Write() with ZX_ERR_INTERNAL instead of
  //    hanging.
  {
    std::vector<uint8_t> data = MakePattern(64, 0x01, 1);
    PendingWrite write;
    StartWrite(data, write);
    driver_test_.runtime().RunUntilIdle();
    bulk_out->WaitForPendingRequests(1);

    driver_test_.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
      env.usb_fidl().fake_endpoint(kBulkOutAddr).SendCompletionWithoutRequest(ZX_OK, 64);
    });
    RunUntil([&]() { return write.done; });
    EXPECT_STATUS(write.status, ZX_ERR_INTERNAL);

    // Drain the still-queued real OUT request when no write_context_ is active: safely recycled.
    CompleteRequest(kBulkOutAddr, ZX_OK, data.size());
    EXPECT_EQ(bulk_out->pending_request_count(), 0u);
  }

  // 2. Out-of-range transfer_size and region.offset on a bulk OUT completion during a refill write
  //    must be handled safely with offset reset to 0 on the refilled request.
  {
    std::vector<uint8_t> refill_data =
        MakePattern((static_cast<size_t>(kWriteRequestCount) + 1) * kUsbBufferSize, 0x20, 3);
    const size_t out_total_before = bulk_out->TotalQueuedCount();
    PendingWrite write;
    StartWrite(refill_data, write);
    driver_test_.runtime().RunUntilIdle();
    bulk_out->WaitForPendingRequests(kWriteRequestCount);

    CompleteBatch(kBulkOutAddr, {BatchCompletionSpec{
                                    .status = ZX_OK,
                                    .actual_or_data = kUsbBufferSize,
                                    .override_transfer_size = kUsbBufferSize + 1,
                                    .override_region_offset = kUsbBufferSize + 64,
                                }});
    bulk_out->WaitForTotalQueued(out_total_before + kWriteRequestCount + 1);
    const size_t refilled_idx = kWriteRequestCount - 1;
    zx::result<uint64_t> refilled_offset = bulk_out->PendingRequestOffsetAt(refilled_idx);
    ASSERT_OK(refilled_offset.status_value());
    EXPECT_EQ(*refilled_offset, 0u);
    zx::result<std::vector<uint8_t>> refilled_chunk =
        bulk_out->ReadPendingRequestDataAt(refilled_idx);
    ASSERT_OK(refilled_chunk.status_value());
    const auto refill_offset =
        static_cast<std::ptrdiff_t>(static_cast<size_t>(kWriteRequestCount) * kUsbBufferSize);
    EXPECT_EQ(*refilled_chunk,
              std::vector<uint8_t>(refill_data.begin() + refill_offset, refill_data.end()));

    std::vector<BatchCompletionSpec> drain(
        kWriteRequestCount, BatchCompletionSpec{.status = ZX_OK, .actual_or_data = kUsbBufferSize});
    CompleteBatch(kBulkOutAddr, std::move(drain));
    RunUntil([&]() { return write.done; });
    EXPECT_OK(write.status);
  }

  // 3. Empty data, unset data, multi-region (data.size() == 2), unknown vmo_id on bulk OUT must
  //    each fail the pending Write() with ZX_ERR_INTERNAL instead of hanging.
  struct OutMalformedCase {
    const char* name;
    BatchCompletionSpec spec;
  };
  const std::array<OutMalformedCase, 4> kOutCases = {{
      {
          .name = "empty data",
          .spec = BatchCompletionSpec{
              .status = ZX_OK, .actual_or_data = size_t{64}, .clear_request_data = true},
      },
      {
          .name = "unset data",
          .spec = BatchCompletionSpec{
              .status = ZX_OK, .actual_or_data = size_t{64}, .unset_request_data = true},
      },
      {
          .name = "multi-region data.size() == 2",
          .spec = BatchCompletionSpec{
              .status = ZX_OK, .actual_or_data = size_t{64}, .duplicate_region = true},
      },
      {
          .name = "unknown vmo_id",
          .spec = BatchCompletionSpec{
              .status = ZX_OK, .actual_or_data = size_t{64}, .override_vmo_id = 0xDEADBEEFu},
      },
  }};

  for (const auto& test_case : kOutCases) {
    SCOPED_TRACE(test_case.name);
    std::vector<uint8_t> data = MakePattern(64, 0x44, 1);
    PendingWrite write;
    StartWrite(data, write);
    driver_test_.runtime().RunUntilIdle();
    bulk_out->WaitForPendingRequests(1);

    CompleteBatch(kBulkOutAddr, {test_case.spec});
    RunUntil([&]() { return write.done; });
    EXPECT_STATUS(write.status, ZX_ERR_INTERNAL);
    EXPECT_EQ(bulk_out->pending_request_count(), 0u);
  }

  // Remaining valid bulk OUT requests still work cleanly.
  std::vector<uint8_t> final_tx = MakePattern(48, 0x90, 2);
  PendingWrite good_write;
  StartWrite(final_tx, good_write);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(1);
  zx::result<std::vector<uint8_t>> verified_tx = bulk_out->ReadPendingRequestDataAt(0);
  ASSERT_OK(verified_tx.status_value());
  EXPECT_EQ(*verified_tx, final_tx);
  CompleteRequest(kBulkOutAddr, ZX_OK, final_tx.size());
  RunUntil([&]() { return good_write.done; });
  EXPECT_OK(good_write.status);
}

TEST_F(UsbCdcAcmDeviceTest, WriteOrphanedRequestsTrackedInStaleSetAcrossSubsequentWrite) {
  CustomFakeEndpoint* bulk_out = Endpoint(kBulkOutAddr);

  std::vector<uint8_t> write1_data = MakePattern(size_t{2} * kUsbBufferSize, 0x35, 1);
  PendingWrite write1;
  StartWrite(write1_data, write1);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(2);

  // Complete 1st request normally, then deliver a missing-request completion so write1 fails
  // immediately with ZX_ERR_INTERNAL while the 2nd real request remains queued on the endpoint.
  CompleteRequest(kBulkOutAddr, ZX_OK, kUsbBufferSize);
  driver_test_.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
    env.usb_fidl().fake_endpoint(kBulkOutAddr).SendCompletionWithoutRequest(ZX_OK, 64);
  });
  RunUntil([&]() { return write1.done; });
  EXPECT_STATUS(write1.status, ZX_ERR_INTERNAL);
  EXPECT_EQ(bulk_out->pending_request_count(), 1u);

  // Start write2 before the orphaned request drains; its late completion must be absorbed by
  // stale_out_vmo_ids_ rather than completing write2 prematurely.
  std::vector<uint8_t> write2_data = MakePattern(kUsbBufferSize, 0x46, 2);
  PendingWrite write2;
  StartWrite(write2_data, write2);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(2);

  CompleteRequest(kBulkOutAddr, ZX_OK, kUsbBufferSize);
  SyncBarrierGetInfo();
  EXPECT_FALSE(write2.done);
  EXPECT_EQ(bulk_out->pending_request_count(), 1u);

  CompleteRequest(kBulkOutAddr, ZX_OK, kUsbBufferSize);
  RunUntil([&]() { return write2.done; });
  EXPECT_OK(write2.status);
  VerifyFullWritePoolHealthy();
}

TEST_F(UsbCdcAcmDeviceTest, WriteMalformedUntrackedVmoCompletionDoesNotWedgeDrainOrHaltClear) {
  CustomFakeEndpoint* bulk_out = Endpoint(kBulkOutAddr);
  driver_test_.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
    env.fake_usb().TakeResetEndpointCalls();
    env.fake_usb().TakeControlTransfers();
    env.fake_usb().set_reset_endpoint_status(ZX_OK);
  });

  // Case 1: A 2-request write receives ZX_ERR_IO_REFUSED on the 1st request and a malformed
  // completion without a tracked vmo_id (clear_request_data) on the 2nd. No live requests remain on
  // the endpoint, so ClearEndpointHalt() must run immediately without wedging subsequent writes.
  {
    std::vector<uint8_t> write1_data = MakePattern(size_t{2} * kUsbBufferSize, 0x51, 1);
    PendingWrite write1;
    StartWrite(write1_data, write1);
    driver_test_.runtime().RunUntilIdle();
    bulk_out->WaitForPendingRequests(2);

    CompleteBatch(kBulkOutAddr, {
                                    BatchCompletionSpec{
                                        .status = ZX_ERR_IO_REFUSED,
                                        .actual_or_data = size_t{0},
                                    },
                                    BatchCompletionSpec{
                                        .status = ZX_OK,
                                        .actual_or_data = size_t{64},
                                        .clear_request_data = true,
                                    },
                                });
    RunUntil([&]() { return write1.done; });
    EXPECT_STATUS(write1.status, ZX_ERR_IO_REFUSED);
    EXPECT_EQ(bulk_out->pending_request_count(), 0u);

    std::vector<uint8_t> resets;
    std::vector<ControlTransfer> transfers;
    driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
      resets = env.fake_usb().TakeResetEndpointCalls();
      transfers = env.fake_usb().TakeControlTransfers();
    });
    EXPECT_EQ(resets, (std::vector<uint8_t>{kBulkOutAddr}));
    ASSERT_EQ(transfers.size(), 1u);
    EXPECT_EQ(transfers[0].request,
              fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature));
    EXPECT_EQ(transfers[0].index, kBulkOutAddr);

    std::vector<uint8_t> write2_data = MakePattern(64, 0x52, 1);
    PendingWrite write2;
    StartWrite(write2_data, write2);
    driver_test_.runtime().RunUntilIdle();
    bulk_out->WaitForPendingRequests(1);
    CompleteRequest(kBulkOutAddr, ZX_OK, write2_data.size());
    RunUntil([&]() { return write2.done; });
    EXPECT_OK(write2.status);
  }

  // Case 2: A 2-request write hits a malformed override_vmo_id completion (leaving 1 unrecoverable
  // ID plus 1 live request) and a non-terminal CancelAll() failure sets stale_out_drain_pending_.
  // Subsequent writes must still gate with ZX_ERR_SHOULD_WAIT until the 1 real request drains, then
  // unblock and clear any stale halt once it completes.
  {
    std::vector<uint8_t> write3_data = MakePattern(size_t{2} * kUsbBufferSize, 0x53, 1);
    PendingWrite write3;
    StartWrite(write3_data, write3);
    driver_test_.runtime().RunUntilIdle();
    bulk_out->WaitForPendingRequests(2);

    bulk_out->set_cancel_all_error(ZX_ERR_IO, /*clear_requests=*/false);
    CompleteBatch(kBulkOutAddr, {BatchCompletionSpec{
                                    .status = ZX_OK,
                                    .actual_or_data = size_t{64},
                                    .override_vmo_id = 0xDEADBEEFu,
                                }});
    driver_test_.runtime().RunUntilIdle();
    EXPECT_FALSE(write3.done);
    EXPECT_EQ(bulk_out->pending_request_count(), 1u);

    PendingCancelAll cancel;
    StartCancelAll(cancel);
    RunUntil([&]() { return write3.done && cancel.done; });
    EXPECT_STATUS(write3.status, ZX_ERR_INTERNAL);
    EXPECT_OK(cancel.transport_status);
    bulk_out->set_cancel_all_error(std::nullopt);

    std::vector<uint8_t> write4_data = MakePattern(64, 0x54, 1);
    PendingWrite write4;
    StartWrite(write4_data, write4);
    RunUntil([&]() { return write4.done; });
    EXPECT_STATUS(write4.status, ZX_ERR_SHOULD_WAIT);

    CompleteRequest(kBulkOutAddr, ZX_ERR_IO_REFUSED, size_t{0});
    EXPECT_EQ(bulk_out->pending_request_count(), 0u);

    std::vector<uint8_t> resets;
    std::vector<ControlTransfer> transfers;
    driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
      resets = env.fake_usb().TakeResetEndpointCalls();
      transfers = env.fake_usb().TakeControlTransfers();
    });
    EXPECT_EQ(resets, (std::vector<uint8_t>{kBulkOutAddr}));
    ASSERT_EQ(transfers.size(), 1u);
    EXPECT_EQ(transfers[0].request,
              fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature));
    EXPECT_EQ(transfers[0].index, kBulkOutAddr);

    PendingWrite write5;
    StartWrite(write4_data, write5);
    driver_test_.runtime().RunUntilIdle();
    bulk_out->WaitForPendingRequests(1);
    CompleteRequest(kBulkOutAddr, ZX_OK, write4_data.size());
    RunUntil([&]() { return write5.done; });
    EXPECT_OK(write5.status);
  }

  // Case 3: A malformed completion without a tracked vmo_id (clear_request_data) arriving while
  // !write_context_ during an active stale drain must count toward unrecoverable stale VMOs,
  // unblock subsequent writes, and still trigger deferred ClearEndpointHalt() on ZX_ERR_IO_REFUSED.
  {
    std::vector<uint8_t> write6_data = MakePattern(64, 0x55, 1);
    PendingWrite write6;
    StartWrite(write6_data, write6);
    driver_test_.runtime().RunUntilIdle();
    bulk_out->WaitForPendingRequests(1);

    bulk_out->set_cancel_all_error(ZX_ERR_IO, /*clear_requests=*/false);
    PendingCancelAll cancel2;
    StartCancelAll(cancel2);
    RunUntil([&]() { return write6.done && cancel2.done; });
    EXPECT_STATUS(write6.status, ZX_ERR_CANCELED);
    EXPECT_OK(cancel2.transport_status);
    bulk_out->set_cancel_all_error(std::nullopt);

    std::vector<uint8_t> write7_data = MakePattern(64, 0x56, 1);
    PendingWrite write7;
    StartWrite(write7_data, write7);
    RunUntil([&]() { return write7.done; });
    EXPECT_STATUS(write7.status, ZX_ERR_SHOULD_WAIT);

    driver_test_.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
      env.fake_usb().TakeResetEndpointCalls();
      env.fake_usb().TakeControlTransfers();
    });
    CompleteBatch(kBulkOutAddr, {BatchCompletionSpec{
                                    .status = ZX_ERR_IO_REFUSED,
                                    .actual_or_data = size_t{0},
                                    .clear_request_data = true,
                                }});
    EXPECT_EQ(bulk_out->pending_request_count(), 0u);

    std::vector<uint8_t> resets;
    std::vector<ControlTransfer> transfers;
    driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
      resets = env.fake_usb().TakeResetEndpointCalls();
      transfers = env.fake_usb().TakeControlTransfers();
    });
    EXPECT_EQ(resets, (std::vector<uint8_t>{kBulkOutAddr}));
    ASSERT_EQ(transfers.size(), 1u);
    EXPECT_EQ(transfers[0].request,
              fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature));
    EXPECT_EQ(transfers[0].index, kBulkOutAddr);

    PendingWrite write8;
    StartWrite(write7_data, write8);
    driver_test_.runtime().RunUntilIdle();
    bulk_out->WaitForPendingRequests(1);
    CompleteRequest(kBulkOutAddr, ZX_OK, write7_data.size());
    RunUntil([&]() { return write8.done; });
    EXPECT_OK(write8.status);
  }
}

TEST_F(UsbCdcAcmDeviceTest, WriteIoRefusedFinishAndStaleDrainInSameBatchClearsHaltOnce) {
  CustomFakeEndpoint* bulk_out = Endpoint(kBulkOutAddr);
  driver_test_.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
    env.fake_usb().TakeResetEndpointCalls();
    env.fake_usb().TakeControlTransfers();
    env.fake_usb().set_reset_endpoint_status(ZX_OK);
  });

  // Orphan 1 bulk OUT request into stale_out_vmo_ids_ without setting stale_out_drain_pending_.
  std::vector<uint8_t> write1_data = MakePattern(size_t{2} * kUsbBufferSize, 0x61, 1);
  PendingWrite write1;
  StartWrite(write1_data, write1);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(2);
  CompleteRequest(kBulkOutAddr, ZX_OK, kUsbBufferSize);
  driver_test_.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
    env.usb_fidl().fake_endpoint(kBulkOutAddr).SendCompletionWithoutRequest(ZX_OK, 64);
  });
  RunUntil([&]() { return write1.done; });
  EXPECT_STATUS(write1.status, ZX_ERR_INTERNAL);
  EXPECT_EQ(bulk_out->pending_request_count(), 1u);

  zx::result<uint64_t> stale_vmo_id = bulk_out->PendingRequestVmoIdAt(0);
  ASSERT_OK(stale_vmo_id.status_value());

  // Start write2 while stale_vmo_id is still queued in bulk_out_ep_.
  std::vector<uint8_t> write2_data = MakePattern(kUsbBufferSize, 0x62, 1);
  PendingWrite write2;
  StartWrite(write2_data, write2);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(2);

  zx::result<uint64_t> active_vmo_id = bulk_out->PendingRequestVmoIdAt(1);
  ASSERT_OK(active_vmo_id.status_value());

  // Deliver a single batch that completes write2 with ZX_ERR_IO_REFUSED first (deferring halt
  // clear while stale_vmo_id is non-empty) and drains stale_vmo_id second: ClearEndpointHalt()
  // must run exactly once, not twice.
  CompleteBatch(kBulkOutAddr, {
                                  BatchCompletionSpec{
                                      .status = ZX_ERR_IO_REFUSED,
                                      .actual_or_data = size_t{0},
                                      .override_vmo_id = *active_vmo_id,
                                  },
                                  BatchCompletionSpec{
                                      .status = ZX_OK,
                                      .actual_or_data = kUsbBufferSize,
                                      .override_vmo_id = *stale_vmo_id,
                                  },
                              });
  RunUntil([&]() { return write2.done; });
  EXPECT_STATUS(write2.status, ZX_ERR_IO_REFUSED);
  EXPECT_EQ(bulk_out->pending_request_count(), 0u);

  std::vector<uint8_t> resets;
  std::vector<ControlTransfer> transfers;
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
    resets = env.fake_usb().TakeResetEndpointCalls();
    transfers = env.fake_usb().TakeControlTransfers();
  });
  EXPECT_EQ(resets, (std::vector<uint8_t>{kBulkOutAddr}));
  ASSERT_EQ(transfers.size(), 1u);
  EXPECT_EQ(transfers[0].request, fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature));
  EXPECT_EQ(transfers[0].index, kBulkOutAddr);
}

TEST_F(UsbCdcAcmDeviceTest, WriteDropsSpuriousAndSameBatchDuplicateVmoCompletions) {
  CustomFakeEndpoint* bulk_out = Endpoint(kBulkOutAddr);

  // 1. Capture a valid registered VMO ID from an active write, then trigger a refill and
  // deliver a same-batch duplicate completion for that VMO ID while it is queued in to_queue.
  std::vector<uint8_t> refill_data =
      MakePattern((static_cast<size_t>(kWriteRequestCount) + 1) * kUsbBufferSize, 0x51, 3);
  PendingWrite write1;
  StartWrite(refill_data, write1);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForPendingRequests(kWriteRequestCount);

  zx::result<uint64_t> dup_vmo_id = bulk_out->PendingRequestVmoIdAt(0);
  ASSERT_OK(dup_vmo_id.status_value());

  const size_t total_before = bulk_out->TotalQueuedCount();
  zx_status_t dup_status = ZX_ERR_INTERNAL;
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
    dup_status = env.usb_fidl()
                     .fake_endpoint(kBulkOutAddr)
                     .CompleteFrontWithSameBatchDuplicate(ZX_OK, kUsbBufferSize);
  });
  ASSERT_OK(dup_status);
  driver_test_.runtime().RunUntilIdle();
  bulk_out->WaitForTotalQueued(total_before + 1);
  EXPECT_FALSE(write1.done);
  EXPECT_EQ(bulk_out->pending_request_count(), static_cast<size_t>(kWriteRequestCount));

  std::vector<BatchCompletionSpec> drain(
      kWriteRequestCount, BatchCompletionSpec{.status = ZX_OK, .actual_or_data = kUsbBufferSize});
  CompleteBatch(kBulkOutAddr, std::move(drain));
  RunUntil([&]() { return write1.done; });
  EXPECT_OK(write1.status);

  // 2. Deliver an untracked valid-VMO completion while no write_context_ is active and the free
  // pool is full: must drop without calling PutRequest() (which would overflow free_reqs_).
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
    env.usb_fidl().fake_endpoint(kBulkOutAddr).SendSpuriousCompletion(*dup_vmo_id, ZX_OK, 64);
  });
  SyncBarrierGetInfo();
  VerifyFullWritePoolHealthy();
}

TEST_F(UsbCdcAcmDeviceTest, ReadDropsSpuriousAndSameBatchDuplicateVmoCompletions) {
  CustomFakeEndpoint* bulk_in = Endpoint(kBulkInAddr);

  // 1. Deliver a completion together with a same-batch duplicate for that same VMO ID while
  // read1 is parked: only the first completion satisfies read1 and re-queues, while the
  // duplicate is dropped without buffering a duplicate payload or calling PutRequest().
  PendingRead read1;
  StartRead(read1);
  SyncBarrierGetInfo();

  zx_status_t dup_status = ZX_ERR_INTERNAL;
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
    dup_status = env.usb_fidl()
                     .fake_endpoint(kBulkInAddr)
                     .CompleteFrontWithSameBatchDuplicate(ZX_OK, size_t{4});
  });
  ASSERT_OK(dup_status);
  RunUntil([&]() { return read1.done; });
  EXPECT_OK(read1.status);
  EXPECT_EQ(read1.data.size(), 4u);
  driver_test_.runtime().RunUntilIdle();
  bulk_in->WaitForTotalQueued(kReadRequestCount + 1);
  EXPECT_EQ(bulk_in->pending_request_count(), static_cast<size_t>(kReadRequestCount));

  // 2. Buffer a real read completion (removing its VMO ID from active_in_vmo_ids_), then send
  // a spurious completion reusing that buffered VMO ID: must drop cleanly without duplicating
  // data or overflowing PutRequest().
  zx::result<uint64_t> buffered_vmo_id = bulk_in->PendingRequestVmoIdAt(0);
  ASSERT_OK(buffered_vmo_id.status_value());
  const std::vector<uint8_t> chunk = {0x5A, 0x6B, 0x7C};
  CompleteRequest(kBulkInAddr, ZX_OK, chunk);
  EXPECT_EQ(bulk_in->pending_request_count(), static_cast<size_t>(kReadRequestCount - 1));

  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
    env.usb_fidl().fake_endpoint(kBulkInAddr).SendSpuriousCompletion(*buffered_vmo_id, ZX_OK, 3);
  });
  SyncBarrierGetInfo();

  PendingRead read2;
  StartRead(read2);
  RunUntil([&]() { return read2.done; });
  EXPECT_OK(read2.status);
  EXPECT_EQ(read2.data, chunk);
  driver_test_.runtime().RunUntilIdle();
  bulk_in->WaitForTotalQueued(kReadRequestCount + 2);
  EXPECT_EQ(bulk_in->pending_request_count(), static_cast<size_t>(kReadRequestCount));

  // 3. Deliver kReadRequestCount request-less completions while read3 is parked: in_flight_reads_
  // must stay unchanged so read3 stays parked until a real completion arrives.
  PendingRead read3;
  StartRead(read3);
  SyncBarrierGetInfo();
  driver_test_.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
    auto& ep = env.usb_fidl().fake_endpoint(kBulkInAddr);
    for (int32_t i = 0; i < kReadRequestCount; ++i) {
      ep.SendCompletionWithoutRequest(ZX_OK, 4);
    }
  });
  SyncBarrierGetInfo();
  EXPECT_FALSE(read3.done);

  const std::vector<uint8_t> final_chunk = {0x12, 0x34};
  CompleteRequest(kBulkInAddr, ZX_OK, final_chunk);
  RunUntil([&]() { return read3.done; });
  EXPECT_OK(read3.status);
  EXPECT_EQ(read3.data, final_chunk);
}

TEST_F(UsbCdcAcmDeviceTest, GetInfoEnableAndConfigControlTransfers) {
  // 1. GetInfo() returns generic serial class; Enable(true/false) succeed.
  SyncBarrierGetInfo();
  EXPECT_OK(SyncEnable(true));
  EXPECT_OK(SyncEnable(false));
  EXPECT_OK(SyncEnable(true));

  // 2. Verify initial default SetLineCoding control transfer emitted by Start().
  std::vector<ControlTransfer> transfers;
  driver_test_.RunInEnvironmentTypeContext(
      [&](UsbCdcAcmTestEnvironment& env) { transfers = env.fake_usb().TakeControlTransfers(); });
  ASSERT_EQ(transfers.size(), 1u);
  EXPECT_FALSE(transfers[0].is_in);
  EXPECT_EQ(transfers[0].request_type, kClassInterfaceOut);
  EXPECT_EQ(transfers[0].request, kUsbCdcAcmSetLineCoding);
  EXPECT_EQ(transfers[0].value, 0u);
  EXPECT_EQ(transfers[0].index, kCommInterfaceNum);
  EXPECT_EQ(transfers[0].data, EncodeLineCoding(UsbCdcAcmLineCoding{
                                   .dwDTERate = kDefaultBaudRate,
                                   .bCharFormat = 0,
                                   .bParityType = 0,
                                   .bDataBits = 8,
                               }));

  // 3. Re-applying the active config is a no-op (zero control transfers).
  EXPECT_OK(SyncConfig(kDefaultBaudRate, kDefaultConfig));
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbCdcAcmTestEnvironment& env) { EXPECT_EQ(env.fake_usb().ControlTransferCount(), 0u); });

  // 4. Explicit valid configs (7E2, then 5O1, then 6N1).
  constexpr uint32_t kConfig7E2 = fserialimpl::wire::kSerialDataBits7 |
                                  fserialimpl::wire::kSerialStopBits2 |
                                  fserialimpl::wire::kSerialParityEven;
  EXPECT_OK(SyncConfig(9600, kConfig7E2));
  driver_test_.RunInEnvironmentTypeContext(
      [&](UsbCdcAcmTestEnvironment& env) { transfers = env.fake_usb().TakeControlTransfers(); });
  ASSERT_EQ(transfers.size(), 1u);
  EXPECT_FALSE(transfers[0].is_in);
  EXPECT_EQ(transfers[0].request, kUsbCdcAcmSetLineCoding);
  EXPECT_EQ(transfers[0].data, EncodeLineCoding(UsbCdcAcmLineCoding{
                                   .dwDTERate = 9600,
                                   .bCharFormat = 2,
                                   .bParityType = 2,
                                   .bDataBits = 7,
                               }));

  constexpr uint32_t kConfig5O1 = fserialimpl::wire::kSerialDataBits5 |
                                  fserialimpl::wire::kSerialStopBits1 |
                                  fserialimpl::wire::kSerialParityOdd;
  EXPECT_OK(SyncConfig(57600, kConfig5O1));
  driver_test_.RunInEnvironmentTypeContext(
      [&](UsbCdcAcmTestEnvironment& env) { transfers = env.fake_usb().TakeControlTransfers(); });
  ASSERT_EQ(transfers.size(), 1u);
  EXPECT_EQ(transfers[0].data, EncodeLineCoding(UsbCdcAcmLineCoding{
                                   .dwDTERate = 57600,
                                   .bCharFormat = 0,
                                   .bParityType = 1,
                                   .bDataBits = 5,
                               }));

  // 5. kSerialSetBaudRateOnly fetches existing line coding via ControlIn then updates only
  //    dwDTERate via ControlOut.
  EXPECT_OK(SyncConfig(230400, fserialimpl::wire::kSerialSetBaudRateOnly));
  driver_test_.RunInEnvironmentTypeContext(
      [&](UsbCdcAcmTestEnvironment& env) { transfers = env.fake_usb().TakeControlTransfers(); });
  ASSERT_EQ(transfers.size(), 2u);
  EXPECT_TRUE(transfers[0].is_in);
  EXPECT_EQ(transfers[0].request_type, kClassInterfaceIn);
  EXPECT_EQ(transfers[0].request, kUsbCdcAcmGetLineCoding);
  EXPECT_EQ(transfers[0].value, 0u);
  EXPECT_EQ(transfers[0].index, kCommInterfaceNum);
  EXPECT_EQ(transfers[0].length, sizeof(UsbCdcAcmLineCoding));

  EXPECT_FALSE(transfers[1].is_in);
  EXPECT_EQ(transfers[1].request_type, kClassInterfaceOut);
  EXPECT_EQ(transfers[1].request, kUsbCdcAcmSetLineCoding);
  EXPECT_EQ(transfers[1].data, EncodeLineCoding(UsbCdcAcmLineCoding{
                                   .dwDTERate = 230400,
                                   .bCharFormat = 0,
                                   .bParityType = 1,
                                   .bDataBits = 5,
                               }));

  // 6. kSerialSetBaudRateOnly handles short ControlIn read (ZX_ERR_IO) and ControlIn errors
  //    without issuing ControlOut.
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbCdcAcmTestEnvironment& env) { env.fake_usb().set_control_in_override_len(6); });
  EXPECT_STATUS(SyncConfig(460800, fserialimpl::wire::kSerialSetBaudRateOnly), ZX_ERR_IO);
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
    transfers = env.fake_usb().TakeControlTransfers();
    env.fake_usb().set_control_in_override_len(std::nullopt);
  });
  ASSERT_EQ(transfers.size(), 1u);
  EXPECT_TRUE(transfers[0].is_in);

  driver_test_.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
    env.fake_usb().set_control_in_status(ZX_ERR_IO_REFUSED);
  });
  EXPECT_STATUS(SyncConfig(460800, fserialimpl::wire::kSerialSetBaudRateOnly), ZX_ERR_IO_REFUSED);
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
    transfers = env.fake_usb().TakeControlTransfers();
    env.fake_usb().set_control_in_status(ZX_OK);
  });
  ASSERT_EQ(transfers.size(), 1u);
  EXPECT_TRUE(transfers[0].is_in);

  // 7. Invalid flags (parity bits == kSerialParityMask) fail with ZX_ERR_INVALID_ARGS and emit no
  //    control transfers.
  constexpr uint32_t kInvalidParityFlags = fserialimpl::wire::kSerialDataBits8 |
                                           fserialimpl::wire::kSerialStopBits1 |
                                           fserialimpl::wire::kSerialParityMask;
  EXPECT_STATUS(SyncConfig(115200, kInvalidParityFlags), ZX_ERR_INVALID_ARGS);
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbCdcAcmTestEnvironment& env) { EXPECT_EQ(env.fake_usb().ControlTransferCount(), 0u); });

  // 8. ControlOut failure propagates and does not cache the failed configuration.
  constexpr uint32_t kConfig6N1 = fserialimpl::wire::kSerialDataBits6 |
                                  fserialimpl::wire::kSerialStopBits1 |
                                  fserialimpl::wire::kSerialParityNone;
  driver_test_.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
    env.fake_usb().set_control_out_status(ZX_ERR_IO_REFUSED);
  });
  EXPECT_STATUS(SyncConfig(38400, kConfig6N1), ZX_ERR_IO_REFUSED);
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
    transfers = env.fake_usb().TakeControlTransfers();
    env.fake_usb().set_control_out_status(ZX_OK);
  });
  ASSERT_EQ(transfers.size(), 1u);

  // Retrying the same config after transient ControlOut failure issues SetLineCoding and succeeds.
  EXPECT_OK(SyncConfig(38400, kConfig6N1));
  driver_test_.RunInEnvironmentTypeContext(
      [&](UsbCdcAcmTestEnvironment& env) { transfers = env.fake_usb().TakeControlTransfers(); });
  ASSERT_EQ(transfers.size(), 1u);
  EXPECT_EQ(transfers[0].data, EncodeLineCoding(UsbCdcAcmLineCoding{
                                   .dwDTERate = 38400,
                                   .bCharFormat = 0,
                                   .bParityType = 0,
                                   .bDataBits = 6,
                               }));
}

TEST(UsbCdcAcmLifecycleTest, UnexpectedEndpointUnbindFailsPendingOpsAndRejectsSubsequentOps) {
  constexpr std::array<std::pair<const char*, uint8_t>, 2> kEndpoints = {{
      {"bulk IN", kBulkInAddr},
      {"bulk OUT", kBulkOutAddr},
  }};

  for (const auto& [name, ep_addr] : kEndpoints) {
    SCOPED_TRACE(name);
    fdf_testing::ForegroundDriverTest<FixtureConfig> driver_test;
    ASSERT_OK(driver_test.StartDriver().status_value());

    CustomFakeEndpoint* bulk_in = GetFakeEndpoint(driver_test, kBulkInAddr);
    CustomFakeEndpoint* bulk_out = GetFakeEndpoint(driver_test, kBulkOutAddr);
    bulk_in->WaitForPendingRequests(kReadRequestCount);

    ClientEventHandler event_handler;
    zx::result client_end =
        driver_test.Connect<fserialimpl::Service::Device>(UsbCdcAcmDevice::kDriverName);
    ASSERT_OK(client_end.status_value());
    fdf::WireClient<fserialimpl::Device> client(
        *std::move(client_end), fdf::Dispatcher::GetCurrent()->get(), &event_handler);

    // Park a Read() and queue a Write().
    PendingRead read1;
    {
      fdf::Arena arena('TEST');
      client.buffer(arena)->Read().ThenExactlyOnce(
          [&](fdf::WireUnownedResult<fserialimpl::Device::Read>& result) {
            read1.status = ExtractStatus(result);
            read1.done = true;
          });
    }

    std::vector<uint8_t> write_data = MakePattern(kUsbBufferSize, 0x61, 1);
    PendingWrite write1;
    {
      fdf::Arena arena('TEST');
      client.buffer(arena)
          ->Write(fidl::VectorView<uint8_t>::FromExternal(write_data))
          .ThenExactlyOnce([&](fdf::WireUnownedResult<fserialimpl::Device::Write>& result) {
            write1.status = ExtractStatus(result);
            write1.done = true;
          });
    }
    driver_test.runtime().RunUntilIdle();
    bulk_out->WaitForPendingRequests(1);

    // Unexpected server-side endpoint disconnect must fail both pending Read() and Write() with
    // ZX_ERR_IO_NOT_PRESENT.
    driver_test.RunInEnvironmentTypeContext([ep_addr](UsbCdcAcmTestEnvironment& env) {
      env.usb_fidl().fake_endpoint(ep_addr).Disconnect();
    });
    driver_test.runtime().RunUntil([&]() { return read1.done && write1.done; },
                                   zx::duration::infinite());
    EXPECT_STATUS(read1.status, ZX_ERR_IO_NOT_PRESENT);
    EXPECT_STATUS(write1.status, ZX_ERR_IO_NOT_PRESENT);

    // Subsequent Read() and Write() must immediately fail with ZX_ERR_IO_NOT_PRESENT, and
    // CancelAll() must complete cleanly without hanging.
    PendingRead read2;
    PendingWrite write2;
    PendingCancelAll cancel;
    const size_t out_queued_before = bulk_out->TotalQueuedCount();
    {
      fdf::Arena arena('TEST');
      client.buffer(arena)->Read().ThenExactlyOnce(
          [&](fdf::WireUnownedResult<fserialimpl::Device::Read>& result) {
            read2.status = ExtractStatus(result);
            read2.done = true;
          });
      client.buffer(arena)
          ->Write(fidl::VectorView<uint8_t>::FromExternal(write_data))
          .ThenExactlyOnce([&](fdf::WireUnownedResult<fserialimpl::Device::Write>& result) {
            write2.status = ExtractStatus(result);
            write2.done = true;
          });
      client.buffer(arena)->CancelAll().ThenExactlyOnce(
          [&](fdf::WireUnownedResult<fserialimpl::Device::CancelAll>& result) {
            cancel.transport_status = result.status();
            cancel.done = true;
          });
    }
    driver_test.runtime().RunUntil([&]() { return read2.done && write2.done && cancel.done; },
                                   zx::duration::infinite());
    EXPECT_STATUS(read2.status, ZX_ERR_IO_NOT_PRESENT);
    EXPECT_STATUS(write2.status, ZX_ERR_IO_NOT_PRESENT);
    EXPECT_OK(cancel.transport_status);
    EXPECT_EQ(bulk_out->TotalQueuedCount(), out_queued_before);

    AssertZeroBanjoDataPathCalls(driver_test);
    client = {};
    ASSERT_OK(driver_test.StopDriver().status_value());
  }
}

TEST(UsbCdcAcmLifecycleTest, StartRollbackOnBulkOutInitFailure) {
  // Sub-case 1: Bulk OUT ConnectToEndpoint fails after bulk IN init succeeds.
  {
    SCOPED_TRACE("bulk OUT ConnectToEndpoint fails");
    fdf_testing::ForegroundDriverTest<FixtureConfig> driver_test;
    driver_test.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
      env.usb_fidl().set_connect_error(kBulkOutAddr, ZX_ERR_NO_RESOURCES);
    });

    const zx::result<> start_result = driver_test.StartDriver();
    if (start_result.is_ok()) {
      EXPECT_OK(driver_test.StopDriver().status_value());
    }
    // EndpointClient::Init maps ConnectToEndpoint FIDL domain errors to ZX_ERR_INTERNAL.
    EXPECT_STATUS(start_result.status_value(), ZX_ERR_INTERNAL);

    CustomFakeEndpoint* bulk_in = GetFakeEndpoint(driver_test, kBulkInAddr);
    CustomFakeEndpoint* bulk_out = GetFakeEndpoint(driver_test, kBulkOutAddr);
    EXPECT_EQ(bulk_in->ConnectCount(), 1u);
    EXPECT_EQ(bulk_in->RegisteredVmoCount(), static_cast<size_t>(kReadRequestCount));
    EXPECT_EQ(bulk_in->CancelAllCount(), 1u);
    EXPECT_EQ(bulk_in->TotalQueuedCount(), 0u);
    EXPECT_EQ(bulk_out->ConnectCount(), 0u);
    EXPECT_EQ(bulk_out->CancelAllCount(), 0u);
    WaitForClientCloseUnbind(driver_test, kBulkInAddr);
    AssertZeroBanjoDataPathCalls(driver_test);
  }

  // Sub-case 2: Bulk OUT RegisterVmos returns fewer VMOs than requested after bulk IN succeeds.
  {
    SCOPED_TRACE("bulk OUT RegisterVmos partial failure");
    fdf_testing::ForegroundDriverTest<FixtureConfig> driver_test;
    driver_test.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
      env.usb_fidl().fake_endpoint(kBulkOutAddr).set_max_registered_vmos(kWriteRequestCount - 1);
    });

    const zx::result<> start_result = driver_test.StartDriver();
    if (start_result.is_ok()) {
      EXPECT_OK(driver_test.StopDriver().status_value());
    }
    EXPECT_STATUS(start_result.status_value(), ZX_ERR_NO_MEMORY);

    CustomFakeEndpoint* bulk_in = GetFakeEndpoint(driver_test, kBulkInAddr);
    CustomFakeEndpoint* bulk_out = GetFakeEndpoint(driver_test, kBulkOutAddr);
    EXPECT_EQ(bulk_in->ConnectCount(), 1u);
    EXPECT_EQ(bulk_in->RegisteredVmoCount(), static_cast<size_t>(kReadRequestCount));
    EXPECT_EQ(bulk_in->CancelAllCount(), 1u);
    EXPECT_EQ(bulk_in->TotalQueuedCount(), 0u);
    EXPECT_EQ(bulk_out->ConnectCount(), 1u);
    EXPECT_EQ(bulk_out->RegisteredVmoCount(), static_cast<size_t>(kWriteRequestCount - 1));
    EXPECT_EQ(bulk_out->CancelAllCount(), 1u);
    EXPECT_EQ(bulk_out->TotalQueuedCount(), 0u);
    WaitForClientCloseUnbind(driver_test, kBulkInAddr);
    WaitForClientCloseUnbind(driver_test, kBulkOutAddr);
    AssertZeroBanjoDataPathCalls(driver_test);
  }
}

TEST(UsbCdcAcmLifecycleTest, StopWithPendingOpsAndBufferedReads) {
  // Sub-case 1: Stop() while Read is parked, Write is pending, and a deferred CancelAll is queued.
  {
    SCOPED_TRACE("Stop with parked Read, pending Write, and deferred CancelAll");
    fdf_testing::ForegroundDriverTest<FixtureConfig> driver_test;
    ASSERT_OK(driver_test.StartDriver().status_value());

    CustomFakeEndpoint* bulk_in = GetFakeEndpoint(driver_test, kBulkInAddr);
    CustomFakeEndpoint* bulk_out = GetFakeEndpoint(driver_test, kBulkOutAddr);
    bulk_in->WaitForPendingRequests(kReadRequestCount);
    bulk_out->set_defer_cancel_completions(true);

    ClientEventHandler event_handler;
    zx::result client_end =
        driver_test.Connect<fserialimpl::Service::Device>(UsbCdcAcmDevice::kDriverName);
    ASSERT_OK(client_end.status_value());
    fdf::WireClient<fserialimpl::Device> client(
        *std::move(client_end), fdf::Dispatcher::GetCurrent()->get(), &event_handler);

    std::vector<std::string> completion_order;
    std::vector<uint8_t> write_data = MakePattern(size_t{2} * kUsbBufferSize, 0x15, 3);
    PendingWrite write;
    {
      fdf::Arena arena('TEST');
      client.buffer(arena)
          ->Write(fidl::VectorView<uint8_t>::FromExternal(write_data))
          .ThenExactlyOnce([&](fdf::WireUnownedResult<fserialimpl::Device::Write>& result) {
            write.status = ExtractStatus(result);
            write.done = true;
            completion_order.emplace_back("write");
          });
    }
    driver_test.runtime().RunUntilIdle();
    bulk_out->WaitForPendingRequests(2);

    // Defer CancelAll on the pending Write, then park a new Read() afterwards.
    PendingCancelAll cancel;
    {
      fdf::Arena arena('TEST');
      client.buffer(arena)->CancelAll().ThenExactlyOnce(
          [&](fdf::WireUnownedResult<fserialimpl::Device::CancelAll>& result) {
            cancel.transport_status = result.status();
            cancel.done = true;
            completion_order.emplace_back("cancel_all");
          });
    }
    driver_test.runtime().RunUntilIdle();
    bulk_out->WaitForCancelAll(1);
    bulk_in->WaitForCancelAll(1);
    bulk_in->WaitForPendingRequests(kReadRequestCount);

    PendingRead read;
    bool barrier_done = false;
    {
      fdf::Arena arena('TEST');
      client.buffer(arena)->Read().ThenExactlyOnce(
          [&](fdf::WireUnownedResult<fserialimpl::Device::Read>& result) {
            read.status = ExtractStatus(result);
            read.done = true;
            completion_order.emplace_back("read");
          });
      client.buffer(arena)->GetInfo().ThenExactlyOnce(
          [&](fdf::WireUnownedResult<fserialimpl::Device::GetInfo>& result) {
            barrier_done = true;
            EXPECT_TRUE(result.ok());
            if (result.ok()) {
              EXPECT_TRUE(result->is_ok());
            }
          });
    }
    driver_test.runtime().RunUntil([&]() { return barrier_done; }, zx::duration::infinite());
    EXPECT_FALSE(read.done);
    EXPECT_FALSE(write.done);
    EXPECT_FALSE(cancel.done);

    // Stop() must cancel both endpoints, close them, and complete all pending completers.
    ASSERT_OK(driver_test.StopDriver().status_value());
    driver_test.runtime().RunUntil([&]() { return read.done && write.done && cancel.done; },
                                   zx::duration::infinite());

    EXPECT_STATUS(read.status, ZX_ERR_CANCELED);
    EXPECT_STATUS(write.status, ZX_ERR_CANCELED);
    EXPECT_OK(cancel.transport_status);
    EXPECT_EQ(completion_order, (std::vector<std::string>{"read", "write", "cancel_all"}));
    EXPECT_EQ(bulk_in->CancelAllCount(), 2u);
    EXPECT_EQ(bulk_out->CancelAllCount(), 2u);
    EXPECT_EQ(bulk_in->pending_request_count(), 0u);
    EXPECT_EQ(bulk_out->pending_request_count(), 0u);
    WaitForClientCloseUnbind(driver_test, kBulkInAddr);
    WaitForClientCloseUnbind(driver_test, kBulkOutAddr);
    AssertZeroBanjoDataPathCalls(driver_test);
    client = {};
  }

  // Sub-case 2: Stop() while completed reads (including a partially consumed entry) are buffered
  // and a Write is pending.
  {
    SCOPED_TRACE("Stop with buffered completed reads and pending Write");
    fdf_testing::ForegroundDriverTest<FixtureConfig> driver_test;
    ASSERT_OK(driver_test.StartDriver().status_value());

    CustomFakeEndpoint* bulk_in = GetFakeEndpoint(driver_test, kBulkInAddr);
    CustomFakeEndpoint* bulk_out = GetFakeEndpoint(driver_test, kBulkOutAddr);
    bulk_in->WaitForPendingRequests(kReadRequestCount);

    ClientEventHandler event_handler;
    zx::result client_end =
        driver_test.Connect<fserialimpl::Service::Device>(UsbCdcAcmDevice::kDriverName);
    ASSERT_OK(client_end.status_value());
    fdf::WireClient<fserialimpl::Device> client(
        *std::move(client_end), fdf::Dispatcher::GetCurrent()->get(), &event_handler);

    // Complete 5 chunks exceeding fuchsia_io::wire::kMaxBuf so a single Read() leaves the 5th
    // chunk partially consumed (read_offset_ > 0) in completed_reads_queue_, then buffer a 6th.
    std::vector<BatchCompletionSpec> chunks;
    for (size_t i = 0; i < 4; ++i) {
      chunks.push_back(
          BatchCompletionSpec{.status = ZX_OK, .actual_or_data = MakePattern(2000, 0x10, 1)});
    }
    chunks.push_back(
        BatchCompletionSpec{.status = ZX_OK, .actual_or_data = MakePattern(500, 0x50, 1)});
    driver_test.RunInEnvironmentTypeContext([&](UsbCdcAcmTestEnvironment& env) {
      env.usb_fidl().fake_endpoint(kBulkInAddr).CompleteBatch(std::move(chunks));
    });
    driver_test.runtime().RunUntilIdle();

    PendingRead partial_read;
    {
      fdf::Arena arena('TEST');
      client.buffer(arena)->Read().ThenExactlyOnce(
          [&](fdf::WireUnownedResult<fserialimpl::Device::Read>& result) {
            partial_read.status = ExtractStatus(result);
            if (partial_read.status == ZX_OK) {
              const auto& view = result->value()->data;
              partial_read.data.assign(view.begin(), view.end());
            }
            partial_read.done = true;
          });
    }
    driver_test.runtime().RunUntil([&]() { return partial_read.done; }, zx::duration::infinite());
    ASSERT_OK(partial_read.status);
    EXPECT_EQ(partial_read.data.size(), fuchsia_io::wire::kMaxBuf);
    bulk_in->WaitForTotalQueued(kReadRequestCount + 4);

    // Buffer one additional completed read so 2 entries sit in completed_reads_queue_.
    driver_test.RunInEnvironmentTypeContext([](UsbCdcAcmTestEnvironment& env) {
      env.usb_fidl().fake_endpoint(kBulkInAddr).RequestComplete(ZX_OK, MakePattern(300, 0x90, 1));
    });
    driver_test.runtime().RunUntilIdle();
    EXPECT_EQ(bulk_in->pending_request_count(), static_cast<size_t>(kReadRequestCount - 2));

    std::vector<uint8_t> write_data = MakePattern(size_t{2} * kUsbBufferSize, 0x25, 1);
    PendingWrite write;
    {
      fdf::Arena arena('TEST');
      client.buffer(arena)
          ->Write(fidl::VectorView<uint8_t>::FromExternal(write_data))
          .ThenExactlyOnce([&](fdf::WireUnownedResult<fserialimpl::Device::Write>& result) {
            write.status = ExtractStatus(result);
            write.done = true;
          });
    }
    driver_test.runtime().RunUntilIdle();
    bulk_out->WaitForPendingRequests(2);

    ASSERT_OK(driver_test.StopDriver().status_value());
    driver_test.runtime().RunUntil([&]() { return write.done; }, zx::duration::infinite());
    EXPECT_STATUS(write.status, ZX_ERR_CANCELED);
    EXPECT_EQ(bulk_in->CancelAllCount(), 1u);
    EXPECT_EQ(bulk_out->CancelAllCount(), 1u);
    EXPECT_EQ(bulk_in->pending_request_count(), 0u);
    EXPECT_EQ(bulk_out->pending_request_count(), 0u);
    WaitForClientCloseUnbind(driver_test, kBulkInAddr);
    WaitForClientCloseUnbind(driver_test, kBulkOutAddr);
    AssertZeroBanjoDataPathCalls(driver_test);
    client = {};
  }
}

}  // namespace
}  // namespace usb_cdc_acm_serial
