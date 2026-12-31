// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/connectivity/ethernet/drivers/usb-cdc-ecm/usb-cdc-ecm-test-fixture.h"

#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.request/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <fuchsia/hardware/ethernet/c/banjo.h>
#include <fuchsia/hardware/usb/composite/c/banjo.h>
#include <lib/async/cpp/task.h>
#include <lib/ddk/driver.h>
#include <lib/driver/compat/cpp/banjo_server.h>
#include <lib/driver/compat/cpp/device_server.h>
#include <lib/driver/outgoing/cpp/outgoing_directory.h>
#include <lib/fdf/cpp/dispatcher.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
#include <lib/fit/result.h>
#include <lib/zx/result.h>
#include <lib/zx/time.h>
#include <lib/zx/vmo.h>
#include <zircon/assert.h>
#include <zircon/errors.h>
#include <zircon/rights.h>
#include <zircon/types.h>

#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <functional>
#include <initializer_list>
#include <memory>
#include <mutex>
#include <optional>
#include <span>
#include <string>
#include <tuple>
#include <utility>
#include <vector>

#include <fbl/auto_lock.h>
#include <gtest/gtest.h>
#include <usb/cdc.h>
#include <usb/descriptors.h>

#include "src/lib/testing/predicates/status.h"

namespace usb_cdc_ecm_testing {
namespace {

namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace fendpoint = fuchsia_hardware_usb_endpoint;
namespace frequest = fuchsia_hardware_usb_request;

size_t GetCancelAllCount(DriverTest& driver_test, uint8_t ep_addr) {
  size_t count = 0;
  driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    count = env.usb_fidl_server().Endpoint(ep_addr).CancelAllCount();
  });
  return count;
}

size_t GetAutoCompleteCount(DriverTest& driver_test, uint8_t ep_addr) {
  size_t count = 0;
  driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    count = env.usb_fidl_server().Endpoint(ep_addr).AutoCompleteCount();
  });
  return count;
}

void RecordTxStatusCallback(void* cookie, zx_status_t status, ethernet_netbuf_t* netbuf) {
  *static_cast<std::optional<zx_status_t>*>(cookie) = status;
}

}  // namespace

std::vector<uint8_t> BuildDefaultMacStringDescriptor() {
  const size_t expected_str_size = sizeof(usb_string_descriptor_t) + ETH_MAC_SIZE * 4;
  std::vector<uint8_t> out(expected_str_size);
  usb_string_descriptor_t usb_str = {
      .b_length = static_cast<uint8_t>(expected_str_size),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kString),
  };
  std::memcpy(out.data(), &usb_str, sizeof(usb_string_descriptor_t));
  static constexpr uint8_t kUtf16FF[4] = {'F', 0, 'F', 0};
  uint8_t* ptr = out.data() + sizeof(usb_string_descriptor_t);
  for (size_t i = 0; i < ETH_MAC_SIZE; i++) {
    std::memcpy(ptr, kUtf16FF, sizeof(kUtf16FF));
    ptr += sizeof(kUtf16FF);
  }
  return out;
}

std::vector<uint8_t> BuildCommDescriptors(uint16_t mtu, uint16_t int_max_packet_size) {
  std::vector<uint8_t> buffer;
  auto append = [&buffer](const auto& desc) {
    const auto* bytes = reinterpret_cast<const uint8_t*>(&desc);
    buffer.insert(buffer.end(), bytes, bytes + sizeof(desc));
  };

  usb_interface_info_descriptor_t interrupt_ifc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = 0,
      .b_alternate_setting = 0,
      .b_num_endpoints = 1,
      .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kComm),
      .b_interface_sub_class = fidl::ToUnderlying(fdescriptor::CdcSubclass::kEthernet),
      .b_interface_protocol = 0,
      .i_interface = 0,
  };
  append(interrupt_ifc);

  usb_cs_header_interface_descriptor_t cdc_header_desc = {
      .bLength = sizeof(usb_cs_header_interface_descriptor_t),
      .bDescriptorType = fidl::ToUnderlying(fdescriptor::DescriptorType::kCsInterface),
      .bDescriptorSubType = fidl::ToUnderlying(fdescriptor::CdcDescriptorSubtype::kHeader),
      .bcdCDC = 0x0110,
  };
  append(cdc_header_desc);

  usb_cs_ethernet_interface_descriptor_t cdc_eth_ifc = {
      .bLength = sizeof(usb_cs_ethernet_interface_descriptor_t),
      .bDescriptorType = fidl::ToUnderlying(fdescriptor::DescriptorType::kCsInterface),
      .bDescriptorSubType = fidl::ToUnderlying(fdescriptor::CdcDescriptorSubtype::kEthernet),
      .iMACAddress = 1,
      .bmEthernetStatistics = 0,
      .wMaxSegmentSize = mtu,
      .wNumberMCFilters = 0,
      .bNumberPowerFilters = 0,
  };
  append(cdc_eth_ifc);

  usb_endpoint_info_descriptor_t int_ep = {
      .b_length = sizeof(usb_endpoint_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = kTestIntEpAddr,
      .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kInterrupt),
      .w_max_packet_size = int_max_packet_size,
      .b_interval = 8,
  };
  append(int_ep);

  return buffer;
}

std::vector<uint8_t> BuildDataDescriptors() {
  std::vector<uint8_t> buffer;
  auto append = [&buffer](const auto& desc) {
    const auto* bytes = reinterpret_cast<const uint8_t*>(&desc);
    buffer.insert(buffer.end(), bytes, bytes + sizeof(desc));
  };

  usb_interface_info_descriptor_t default_ifc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = 1,
      .b_alternate_setting = 0,
      .b_num_endpoints = 0,
      .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kCdc),
      .b_interface_sub_class = 0,
      .b_interface_protocol = 0,
      .i_interface = 0,
  };
  append(default_ifc);

  usb_interface_info_descriptor_t data_ifc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = 1,
      .b_alternate_setting = 1,
      .b_num_endpoints = 2,
      .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kCdc),
      .b_interface_sub_class = 0,
      .b_interface_protocol = 0,
      .i_interface = 0,
  };
  append(data_ifc);

  usb_endpoint_info_descriptor_t in_ep = {
      .b_length = sizeof(usb_endpoint_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = kTestRxEpAddr,
      .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
      .w_max_packet_size = 512,
      .b_interval = 0,
  };
  append(in_ep);

  usb_endpoint_info_descriptor_t out_ep = {
      .b_length = sizeof(usb_endpoint_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = kTestTxEpAddr,
      .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
      .w_max_packet_size = 512,
      .b_interval = 0,
  };
  append(out_ep);

  return buffer;
}

std::vector<uint8_t> BuildValidCdcEcmDescriptors(uint16_t mtu, uint16_t int_max_packet_size) {
  std::vector<uint8_t> buffer = BuildCommDescriptors(mtu, int_max_packet_size);
  std::vector<uint8_t> data = BuildDataDescriptors();
  buffer.insert(buffer.end(), data.begin(), data.end());
  return buffer;
}

CompletionSpec CompletionSpec::Status(zx_status_t status, size_t actual) {
  return CompletionSpec{.status = status, .data = {}, .actual_override = actual};
}

CompletionSpec CompletionSpec::Data(zx_status_t status, std::vector<uint8_t> data,
                                    std::optional<size_t> actual_override) {
  return CompletionSpec{
      .status = status,
      .data = std::move(data),
      .actual_override = actual_override,
  };
}

FakeCdcEndpoint::FakeCdcEndpoint(uint8_t ep_addr, fit::function<void()> notify_wakeup)
    : ep_addr_(ep_addr), notify_wakeup_(std::move(notify_wakeup)) {}

void FakeCdcEndpoint::Connect(async_dispatcher_t* dispatcher,
                              fidl::ServerEnd<fendpoint::Endpoint> server) {
  binding_.reset();
  uint64_t gen = 0;
  {
    std::scoped_lock lock(mutex_);
    gen = ++binding_gen_;
    connected_ = true;
    connect_count_++;
  }
  binding_.emplace(dispatcher, std::move(server), this,
                   [this, gen](fidl::UnbindInfo) { OnUnbound(gen); });
  notify_wakeup_();
}

void FakeCdcEndpoint::Disconnect(zx_status_t epitaph) {
  {
    std::scoped_lock lock(mutex_);
    connected_ = false;
    requests_.clear();
  }
  if (binding_.has_value()) {
    binding_->Close(epitaph);
  }
  notify_wakeup_();
}

void FakeCdcEndpoint::GetInfo(GetInfoCompleter::Sync& completer) {
  completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
}

void FakeCdcEndpoint::GetAlignmentInfo(GetAlignmentInfoCompleter::Sync& completer) {
  completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
}

void FakeCdcEndpoint::RegisterVmos(RegisterVmosRequest& request,
                                   RegisterVmosCompleter::Sync& completer) {
  std::vector<fendpoint::VmoHandle> ret;
  {
    std::scoped_lock lock(mutex_);
    for (auto& info : request.vmo_ids()) {
      if (register_vmo_limit_.has_value() && ret.size() >= *register_vmo_limit_) {
        break;
      }
      const std::optional<uint64_t> opt_id = info.id();
      if (!opt_id.has_value() || vmos_.contains(*opt_id)) {
        continue;
      }
      const uint64_t id = *opt_id;
      zx::vmo vmo;
      size_t vmo_size = 0;
      std::optional<zx::vmo>& opt_vmo = info.vmo();
      const std::optional<uint64_t> opt_size = info.size();
      if (opt_vmo.has_value()) {
        if (opt_size.has_value()) {
          continue;
        }
        vmo = std::move(*opt_vmo);
        if (!vmo.is_valid() || vmo.get_size(&vmo_size) != ZX_OK || vmo_size == 0) {
          continue;
        }
      } else {
        if (!opt_size.has_value() || *opt_size == 0) {
          continue;
        }
        vmo_size = *opt_size;
        if (zx::vmo::create(vmo_size, 0, &vmo) != ZX_OK) {
          continue;
        }
      }
      zx::vmo dup;
      if (vmo.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup) != ZX_OK) {
        continue;
      }
      vmos_.emplace(id, RegisteredVmo{.vmo = std::move(vmo), .size = vmo_size});
      ret.push_back(std::move(fendpoint::VmoHandle().id(id).vmo(std::move(dup))));
    }
  }
  completer.Reply(std::move(ret));
  notify_wakeup_();
}

void FakeCdcEndpoint::UnregisterVmos(UnregisterVmosRequest& request,
                                     UnregisterVmosCompleter::Sync& completer) {
  fendpoint::EndpointUnregisterVmosResponse response;
  {
    std::scoped_lock lock(mutex_);
    for (const uint64_t id : request.vmo_ids()) {
      if (vmos_.erase(id) == 0) {
        response.failed_vmo_ids().push_back(id);
        response.errors().push_back(ZX_ERR_NOT_FOUND);
      }
    }
  }
  completer.Reply(std::move(response));
}

void FakeCdcEndpoint::QueueRequests(QueueRequestsRequest& request,
                                    QueueRequestsCompleter::Sync& completer) {
  std::vector<fendpoint::Completion> auto_completions;
  {
    std::scoped_lock lock(mutex_);
    total_queued_count_ += request.req().size();
    if (auto_complete_status_.has_value()) {
      const zx_status_t auto_status = *auto_complete_status_;
      auto_completions.reserve(request.req().size());
      for (auto& req : request.req()) {
        auto_completions.push_back(std::move(
            fendpoint::Completion().request(std::move(req)).status(auto_status).transfer_size(0)));
      }
      auto_complete_count_ += auto_completions.size();
    } else {
      for (auto& req : request.req()) {
        requests_.push_back(std::move(req));
      }
    }
  }
  if (!auto_completions.empty() && binding_.has_value()) {
    SendCompletionsChunked(*binding_, std::move(auto_completions));
  }
  notify_wakeup_();
}

void FakeCdcEndpoint::CancelAll(CancelAllCompleter::Sync& completer) {
  std::function<void(FakeCdcEndpoint&)> on_cancel;
  {
    std::scoped_lock lock(mutex_);
    cancel_all_count_++;
    on_cancel = on_cancel_all_;
  }
  if (on_cancel) {
    on_cancel(*this);
  }

  std::vector<fendpoint::Completion> completions;
  zx_status_t reply_status = ZX_OK;
  {
    std::scoped_lock lock(mutex_);
    reply_status = cancel_all_status_;
    completions.reserve(requests_.size());
    while (!requests_.empty()) {
      completions.push_back(std::move(fendpoint::Completion()
                                          .request(std::move(requests_.front()))
                                          .status(ZX_ERR_CANCELED)
                                          .transfer_size(0)));
      requests_.pop_front();
    }
  }
  if (!completions.empty() && binding_.has_value()) {
    SendCompletionsChunked(*binding_, std::move(completions));
  }
  if (reply_status == ZX_OK) {
    completer.Reply(fit::ok());
  } else {
    completer.Reply(fit::as_error(reply_status));
  }
  notify_wakeup_();
}

size_t FakeCdcEndpoint::QueuedCount() const {
  std::scoped_lock lock(mutex_);
  return requests_.size();
}

size_t FakeCdcEndpoint::TotalQueuedCount() const {
  std::scoped_lock lock(mutex_);
  return total_queued_count_;
}

size_t FakeCdcEndpoint::CancelAllCount() const {
  std::scoped_lock lock(mutex_);
  return cancel_all_count_;
}

size_t FakeCdcEndpoint::UnbindCount() const {
  std::scoped_lock lock(mutex_);
  return unbind_count_;
}

size_t FakeCdcEndpoint::AutoCompleteCount() const {
  std::scoped_lock lock(mutex_);
  return auto_complete_count_;
}

void FakeCdcEndpoint::ResetAutoCompleteCount() {
  std::scoped_lock lock(mutex_);
  auto_complete_count_ = 0;
}

void FakeCdcEndpoint::SetAutoCompleteStatus(std::optional<zx_status_t> status) {
  std::scoped_lock lock(mutex_);
  auto_complete_status_ = status;
}

void FakeCdcEndpoint::SetRegisterVmoLimit(std::optional<size_t> limit) {
  std::scoped_lock lock(mutex_);
  register_vmo_limit_ = limit;
}

void FakeCdcEndpoint::SetCancelAllStatus(zx_status_t status) {
  std::scoped_lock lock(mutex_);
  cancel_all_status_ = status;
}

void FakeCdcEndpoint::SetOnCancelAll(std::function<void(FakeCdcEndpoint&)> cb) {
  std::scoped_lock lock(mutex_);
  on_cancel_all_ = std::move(cb);
}

std::optional<bool> FakeCdcEndpoint::FrontShort() const {
  std::scoped_lock lock(mutex_);
  if (requests_.empty()) {
    return std::nullopt;
  }
  return requests_.front().short_().value_or(false);
}

zx::result<std::vector<uint8_t>> FakeCdcEndpoint::ReadFrontData() const {
  std::scoped_lock lock(mutex_);
  if (requests_.empty()) {
    return zx::error(ZX_ERR_BAD_STATE);
  }
  return ReadRequestDataLocked(requests_.front());
}

zx::result<std::vector<std::vector<uint8_t>>> FakeCdcEndpoint::ReadAllQueuedData() const {
  std::scoped_lock lock(mutex_);
  std::vector<std::vector<uint8_t>> payloads;
  payloads.reserve(requests_.size());
  for (const frequest::Request& req : requests_) {
    zx::result<std::vector<uint8_t>> data = ReadRequestDataLocked(req);
    if (data.is_error()) {
      return data.take_error();
    }
    payloads.push_back(std::move(*data));
  }
  return zx::ok(std::move(payloads));
}

bool FakeCdcEndpoint::CompleteNext(zx_status_t status, size_t actual) {
  return CompleteBatch({CompletionSpec::Status(status, actual)});
}

bool FakeCdcEndpoint::CompleteNext(zx_status_t status, std::vector<uint8_t> data,
                                   std::optional<size_t> actual_override) {
  return CompleteBatch({CompletionSpec::Data(status, std::move(data), actual_override)});
}

bool FakeCdcEndpoint::CompleteBatch(const std::vector<CompletionSpec>& specs) {
  if (!binding_.has_value()) {
    return false;
  }
  const fidl::ServerBinding<fendpoint::Endpoint>& binding = *binding_;
  std::vector<fendpoint::Completion> completions;
  {
    std::scoped_lock lock(mutex_);
    if (!connected_ || requests_.size() < specs.size()) {
      return false;
    }
    completions.reserve(specs.size());
    for (const CompletionSpec& spec : specs) {
      frequest::Request req = std::move(requests_.front());
      requests_.pop_front();
      completions.push_back(BuildCompletionLocked(std::move(req), spec));
    }
  }
  SendCompletionsChunked(binding, std::move(completions));
  return true;
}

bool FakeCdcEndpoint::SendRawCompletions(std::vector<fendpoint::Completion> completions) {
  if (!binding_.has_value()) {
    return false;
  }
  const fidl::ServerBinding<fendpoint::Endpoint>& binding = *binding_;
  {
    std::scoped_lock lock(mutex_);
    if (!connected_) {
      return false;
    }
  }
  SendCompletionsChunked(binding, std::move(completions));
  return true;
}

zx::result<std::vector<uint8_t>> FakeCdcEndpoint::ReadRequestDataLocked(
    const frequest::Request& req) const {
  const auto& data_opt = req.data();
  if (!data_opt.has_value() || data_opt->size() != 1) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  const frequest::BufferRegion& region = data_opt->at(0);
  const std::optional<uint64_t> vmo_id = region.vmo_id();
  const std::optional<uint64_t> offset_opt = region.offset();
  const std::optional<uint64_t> size_opt = region.size();
  if (!vmo_id.has_value() || !offset_opt.has_value() || !size_opt.has_value()) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  auto it = vmos_.find(*vmo_id);
  if (it == vmos_.end()) {
    return zx::error(ZX_ERR_NOT_FOUND);
  }
  const size_t offset = *offset_opt;
  const size_t size = *size_opt;
  if (offset > it->second.size || size > it->second.size - offset) {
    return zx::error(ZX_ERR_OUT_OF_RANGE);
  }
  std::vector<uint8_t> out(size);
  if (size > 0) {
    zx_status_t status = it->second.vmo.read(out.data(), offset, size);
    if (status != ZX_OK) {
      return zx::error(status);
    }
  }
  return zx::ok(std::move(out));
}

void FakeCdcEndpoint::OnUnbound(uint64_t gen) {
  bool should_reset = false;
  {
    std::scoped_lock lock(mutex_);
    if (gen == binding_gen_) {
      connected_ = false;
      should_reset = true;
    }
    unbind_count_++;
  }
  if (should_reset) {
    binding_.reset();
  }
  notify_wakeup_();
}

fendpoint::Completion FakeCdcEndpoint::BuildCompletionLocked(frequest::Request req,
                                                             const CompletionSpec& spec) {
  size_t transfer_size = spec.actual_override.value_or(spec.data.size());
  if (!spec.data.empty()) {
    const auto& opt_data = req.data();
    if (opt_data.has_value() && !opt_data->empty()) {
      const frequest::BufferRegion& region = opt_data->at(0);
      if (const std::optional<uint64_t> vmo_id = region.vmo_id(); vmo_id.has_value()) {
        auto it = vmos_.find(*vmo_id);
        if (it != vmos_.end()) {
          const size_t offset = region.offset().value_or(0);
          ZX_ASSERT(offset <= it->second.size);
          ZX_ASSERT(spec.data.size() <= it->second.size - offset);
          ZX_ASSERT(it->second.vmo.write(spec.data.data(), offset, spec.data.size()) == ZX_OK);
        }
      }
    }
  }
  return std::move(fendpoint::Completion()
                       .request(std::move(req))
                       .status(spec.status)
                       .transfer_size(transfer_size));
}

void FakeCdcEndpoint::SendCompletionsChunked(
    const fidl::ServerBinding<fendpoint::Endpoint>& binding,
    std::vector<fendpoint::Completion> completions) {
  size_t offset = 0;
  while (offset < completions.size()) {
    const size_t count =
        std::min<size_t>(fendpoint::kMaxCompletionsPerEvent, completions.size() - offset);
    std::vector<fendpoint::Completion> chunk;
    chunk.reserve(count);
    for (size_t i = 0; i < count; ++i) {
      chunk.push_back(std::move(completions[offset + i]));
    }
    std::ignore = fidl::SendEvent(binding)->OnCompletion(std::move(chunk));
    offset += count;
  }
}

FakeUsbFidlServer::FakeUsbFidlServer() : descriptors_(BuildValidCdcEcmDescriptors()) {}

void FakeUsbFidlServer::SetDispatcher(async_dispatcher_t* dispatcher) {
  std::scoped_lock lock(mutex_);
  dispatcher_ = dispatcher;
}

fidl::ProtocolHandler<fuchsia_hardware_usb::Usb> FakeUsbFidlServer::CreateHandler(
    async_dispatcher_t* dispatcher) {
  SetDispatcher(dispatcher);
  return bindings_.CreateHandler(this, dispatcher, fidl::kIgnoreBindingClosure);
}

void FakeUsbFidlServer::CloseBindings() { bindings_.CloseAll(ZX_ERR_PEER_CLOSED); }

void FakeUsbFidlServer::SetWakeupDispatcher(async_dispatcher_t* dispatcher) {
  std::scoped_lock lock(wakeup_mutex_);
  wakeup_dispatcher_ = dispatcher;
}

void FakeUsbFidlServer::NotifyWakeup() {
  std::scoped_lock lock(wakeup_mutex_);
  if (wakeup_dispatcher_ != nullptr) {
    async::PostTask(wakeup_dispatcher_, [] {});
  }
}

FakeCdcEndpoint& FakeUsbFidlServer::Endpoint(uint8_t ep_addr) {
  std::scoped_lock lock(mutex_);
  return EndpointLocked(ep_addr);
}

void FakeUsbFidlServer::SetConnectError(uint8_t ep_addr, zx_status_t status) {
  std::scoped_lock lock(mutex_);
  if (status == ZX_OK) {
    connect_errors_.erase(ep_addr);
  } else {
    connect_errors_[ep_addr] = status;
  }
}

std::vector<uint8_t> FakeUsbFidlServer::ConnectedEndpoints() const {
  std::scoped_lock lock(mutex_);
  return connected_endpoints_;
}

size_t FakeUsbFidlServer::ResetEndpointCount(uint8_t ep_addr) const {
  std::scoped_lock lock(mutex_);
  if (ep_addr == kTestIntEpAddr) {
    return int_reset_count_;
  }
  if (ep_addr == kTestRxEpAddr) {
    return rx_reset_count_;
  }
  if (ep_addr == kTestTxEpAddr) {
    return tx_reset_count_;
  }
  return 0;
}

uint16_t FakeUsbFidlServer::last_packet_filter() const {
  std::scoped_lock lock(mutex_);
  return last_packet_filter_;
}

size_t FakeUsbFidlServer::control_out_count() const {
  std::scoped_lock lock(mutex_);
  return control_out_count_;
}

size_t FakeUsbFidlServer::set_interface_count() const {
  std::scoped_lock lock(mutex_);
  return set_interface_count_;
}

void FakeUsbFidlServer::set_control_out_status(zx_status_t status) {
  std::scoped_lock lock(mutex_);
  control_out_status_ = status;
  control_out_statuses_.clear();
}

void FakeUsbFidlServer::set_control_out_statuses(std::initializer_list<zx_status_t> statuses) {
  std::scoped_lock lock(mutex_);
  control_out_statuses_.assign(statuses.begin(), statuses.end());
}

void FakeUsbFidlServer::set_on_control_out(
    std::function<void(uint8_t, uint16_t, fit::callback<void()>)> cb) {
  std::scoped_lock lock(mutex_);
  on_control_out_ = std::move(cb);
}

void FakeUsbFidlServer::set_reset_endpoint_status(zx_status_t status) {
  std::scoped_lock lock(mutex_);
  reset_endpoint_status_ = status;
}

void FakeUsbFidlServer::set_on_reset_endpoint(std::function<void(uint8_t)> cb) {
  std::scoped_lock lock(mutex_);
  on_reset_endpoint_ = std::move(cb);
}

void FakeUsbFidlServer::set_descriptors(std::vector<uint8_t> descriptors) {
  std::scoped_lock lock(mutex_);
  descriptors_ = std::move(descriptors);
}

void FakeUsbFidlServer::set_get_descriptors_status(zx_status_t status) {
  std::scoped_lock lock(mutex_);
  get_descriptors_status_ = status;
}

void FakeUsbFidlServer::AppendDescriptors(std::span<const uint8_t> bytes) {
  std::scoped_lock lock(mutex_);
  descriptors_.insert(descriptors_.end(), bytes.begin(), bytes.end());
}

void FakeUsbFidlServer::GetDescriptors(GetDescriptorsCompleter::Sync& completer) {
  zx_status_t status = ZX_OK;
  std::vector<uint8_t> descriptors;
  {
    std::scoped_lock lock(mutex_);
    status = get_descriptors_status_;
    if (status == ZX_OK) {
      descriptors = descriptors_;
    }
  }
  if (status != ZX_OK) {
    completer.Reply(fit::as_error(status));
  } else {
    completer.Reply(fit::ok(std::move(descriptors)));
  }
  NotifyWakeup();
}

void FakeUsbFidlServer::ControlTransfer(ControlTransferRequest& request,
                                        ControlTransferCompleter::Sync& completer) {
  const fdescriptor::UsbSetup& setup = request.setup();
  if (usb_request_is_in(setup.bm_request_type())) {
    if (!request.write_data().empty() ||
        setup.b_request() != fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor)) {
      completer.Reply(fit::as_error(ZX_ERR_INTERNAL));
      NotifyWakeup();
      return;
    }
    std::vector<uint8_t> mac_str = BuildDefaultMacStringDescriptor();
    if (setup.w_length() < mac_str.size()) {
      completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
      NotifyWakeup();
      return;
    }
    completer.Reply(fit::ok(std::move(mac_str)));
    NotifyWakeup();
    return;
  }

  if (request.write_data().size() != setup.w_length()) {
    completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
    NotifyWakeup();
    return;
  }

  std::function<void(uint8_t, uint16_t, fit::callback<void()>)> on_control_out;
  {
    std::scoped_lock lock(mutex_);
    on_control_out = on_control_out_;
  }

  auto finish = [this, b_request = setup.b_request(), w_value = setup.w_value(),
                 completer = completer.ToAsync()] mutable {
    zx_status_t status = ZX_OK;
    {
      std::scoped_lock lock(mutex_);
      control_out_count_++;
      status = control_out_status_;
      if (!control_out_statuses_.empty()) {
        status = control_out_statuses_.front();
        control_out_statuses_.pop_front();
      }
      if (status == ZX_OK &&
          b_request == fidl::ToUnderlying(fdescriptor::CdcRequest::kSetEthernetPacketFilter)) {
        last_packet_filter_ = w_value;
      }
    }
    if (status != ZX_OK) {
      completer.Reply(fit::as_error(status));
    } else {
      completer.Reply(fit::ok(std::vector<uint8_t>{}));
    }
    NotifyWakeup();
  };

  if (on_control_out) {
    on_control_out(setup.b_request(), setup.w_value(), std::move(finish));
  } else {
    finish();
  }
}

void FakeUsbFidlServer::SetInterface(SetInterfaceRequest& request,
                                     SetInterfaceCompleter::Sync& completer) {
  {
    std::scoped_lock lock(mutex_);
    set_interface_count_++;
  }
  completer.Reply(fit::ok());
  NotifyWakeup();
}

void FakeUsbFidlServer::ResetEndpoint(ResetEndpointRequest& request,
                                      ResetEndpointCompleter::Sync& completer) {
  std::function<void(uint8_t)> on_reset_endpoint;
  zx_status_t status = ZX_OK;
  const uint8_t ep_address = request.ep_address();
  {
    std::scoped_lock lock(mutex_);
    if (ep_address == kTestIntEpAddr) {
      int_reset_count_++;
    } else if (ep_address == kTestRxEpAddr) {
      rx_reset_count_++;
    } else if (ep_address == kTestTxEpAddr) {
      tx_reset_count_++;
    }
    status = reset_endpoint_status_;
    on_reset_endpoint = on_reset_endpoint_;
  }
  if (on_reset_endpoint) {
    on_reset_endpoint(ep_address);
  }
  if (status == ZX_OK) {
    completer.Reply(fit::ok());
  } else {
    completer.Reply(fit::as_error(status));
  }
  NotifyWakeup();
}

void FakeUsbFidlServer::ConnectToEndpoint(ConnectToEndpointRequest& request,
                                          ConnectToEndpointCompleter::Sync& completer) {
  FakeCdcEndpoint* endpoint = nullptr;
  async_dispatcher_t* dispatcher = nullptr;
  zx_status_t error_status = ZX_OK;
  {
    std::scoped_lock lock(mutex_);
    connected_endpoints_.push_back(request.ep_addr());
    if (auto it = connect_errors_.find(request.ep_addr()); it != connect_errors_.end()) {
      error_status = it->second;
    } else {
      endpoint = &EndpointLocked(request.ep_addr());
      dispatcher = dispatcher_;
    }
  }
  if (error_status != ZX_OK) {
    completer.Reply(fit::as_error(error_status));
    NotifyWakeup();
    return;
  }
  ZX_ASSERT(dispatcher != nullptr);
  endpoint->Connect(dispatcher, std::move(request.ep()));
  completer.Reply(fit::ok());
  NotifyWakeup();
}

void FakeUsbFidlServer::NotImplemented_(const std::string& name, fidl::CompleterBase& completer) {
  completer.Close(ZX_ERR_NOT_SUPPORTED);
}

void FakeUsbFidlServer::handle_unknown_method(
    fidl::UnknownMethodMetadata<fuchsia_hardware_usb::Usb> metadata,
    fidl::UnknownMethodCompleter::Sync& completer) {}

FakeCdcEndpoint& FakeUsbFidlServer::EndpointLocked(uint8_t ep_addr) {
  auto [it, inserted] = endpoints_.try_emplace(ep_addr, nullptr);
  if (inserted) {
    it->second = std::make_unique<FakeCdcEndpoint>(ep_addr, [this] { NotifyWakeup(); });
  }
  return *it->second;
}

FakeUsbCompositeServer::FakeUsbCompositeServer(
    fit::function<void(std::span<const uint8_t>)> on_claim_interface)
    : on_claim_interface_(std::move(on_claim_interface)),
      composite_banjo_server_(ZX_PROTOCOL_USB_COMPOSITE, this, &composite_ops_) {
  composite_ops_.get_additional_descriptor_length = CompositeGetAdditionalDescriptorLength;
  composite_ops_.get_additional_descriptor_list = CompositeGetAdditionalDescriptorList;
  composite_ops_.claim_interface = CompositeClaimInterface;
}

compat::DeviceServer::BanjoConfig FakeUsbCompositeServer::GetBanjoConfig() {
  compat::DeviceServer::BanjoConfig config{.default_proto_id = ZX_PROTOCOL_USB_COMPOSITE};
  config.callbacks[ZX_PROTOCOL_USB_COMPOSITE] = composite_banjo_server_.callback();
  return config;
}

size_t FakeUsbCompositeServer::claimed_interface_count() const {
  fbl::AutoLock lock(&mutex_);
  return claimed_interface_count_;
}

void FakeUsbCompositeServer::set_additional_descriptors(
    std::vector<uint8_t> additional_descriptors) {
  fbl::AutoLock lock(&mutex_);
  additional_descriptors_ = std::move(additional_descriptors);
}

size_t FakeUsbCompositeServer::CompositeGetAdditionalDescriptorLength(void* ctx) {
  auto* self = static_cast<FakeUsbCompositeServer*>(ctx);
  fbl::AutoLock lock(&self->mutex_);
  return self->additional_descriptors_.size();
}

zx_status_t FakeUsbCompositeServer::CompositeGetAdditionalDescriptorList(void* ctx,
                                                                         uint8_t* out_descs_buffer,
                                                                         size_t descs_size,
                                                                         size_t* out_descs_actual) {
  auto* self = static_cast<FakeUsbCompositeServer*>(ctx);
  fbl::AutoLock lock(&self->mutex_);
  if (descs_size < self->additional_descriptors_.size()) {
    return ZX_ERR_BUFFER_TOO_SMALL;
  }
  size_t len = self->additional_descriptors_.size();
  if (len > 0) {
    std::memcpy(out_descs_buffer, self->additional_descriptors_.data(), len);
  }
  *out_descs_actual = len;
  return ZX_OK;
}

zx_status_t FakeUsbCompositeServer::CompositeClaimInterface(void* ctx,
                                                            const usb_interface_descriptor_t* desc,
                                                            uint32_t length) {
  auto* self = static_cast<FakeUsbCompositeServer*>(ctx);
  const auto* bytes = reinterpret_cast<const uint8_t*>(desc);
  {
    fbl::AutoLock lock(&self->mutex_);
    self->claimed_interface_count_++;
  }
  if (self->on_claim_interface_) {
    self->on_claim_interface_(std::span<const uint8_t>(bytes, length));
  }
  return ZX_OK;
}

UsbCdcEcmTestEnvironment::UsbCdcEcmTestEnvironment()
    : composite_server_(
          [this](std::span<const uint8_t> bytes) { usb_fidl_server_.AppendDescriptors(bytes); }) {}

zx::result<> UsbCdcEcmTestEnvironment::Serve(fdf::OutgoingDirectory& to_driver_vfs) {
  async_dispatcher_t* dispatcher = fdf::Dispatcher::GetCurrent()->async_dispatcher();
  device_server_.Initialize("default", std::nullopt, composite_server_.GetBanjoConfig());
  zx_status_t status = device_server_.Serve(dispatcher, &to_driver_vfs);
  if (status != ZX_OK) {
    return zx::error(status);
  }
  return to_driver_vfs.AddService<fuchsia_hardware_usb::UsbService>(
      fuchsia_hardware_usb::UsbService::InstanceHandler({
          .device = usb_fidl_server_.CreateHandler(dispatcher),
      }));
}

void RunUntilEvent(DriverTest& driver_test, fit::function<bool()> condition) {
  async_dispatcher_t* fg_dispatcher =
      driver_test.runtime().GetForegroundDispatcher()->async_dispatcher();
  FakeUsbFidlServer* fidl_server = nullptr;
  driver_test.RunInEnvironmentTypeContext(
      [&](UsbCdcEcmTestEnvironment& env) { fidl_server = &env.usb_fidl_server(); });
  fidl_server->SetWakeupDispatcher(fg_dispatcher);
  auto clear_wakeup = fit::defer([&] { fidl_server->SetWakeupDispatcher(nullptr); });
  driver_test.runtime().RunUntil(std::move(condition), zx::duration::infinite());
}

void FlushDriverAndEnv(DriverTest& driver_test) {
  driver_test.runtime().RunUntilIdle();
  driver_test.RunInEnvironmentTypeContext([](UsbCdcEcmTestEnvironment&) {});
  driver_test.runtime().RunUntilIdle();
}

size_t GetQueuedCount(DriverTest& driver_test, uint8_t ep_addr) {
  size_t count = 0;
  driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    count = env.usb_fidl_server().Endpoint(ep_addr).QueuedCount();
  });
  return count;
}

size_t GetTotalQueuedCount(DriverTest& driver_test, uint8_t ep_addr) {
  size_t count = 0;
  driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    count = env.usb_fidl_server().Endpoint(ep_addr).TotalQueuedCount();
  });
  return count;
}

size_t GetUnbindCount(DriverTest& driver_test, uint8_t ep_addr) {
  size_t count = 0;
  driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    count = env.usb_fidl_server().Endpoint(ep_addr).UnbindCount();
  });
  return count;
}

size_t GetResetEndpointCount(DriverTest& driver_test, uint8_t ep_addr) {
  size_t count = 0;
  driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    count = env.usb_fidl_server().ResetEndpointCount(ep_addr);
  });
  return count;
}

void SendNetworkConnectionNotification(DriverTest& driver_test, bool online) {
  RunUntilEvent(driver_test, [&] { return GetQueuedCount(driver_test, kTestIntEpAddr) == 1u; });
  const size_t prev_total = GetTotalQueuedCount(driver_test, kTestIntEpAddr);

  usb_cdc_notification_t notif = {
      .bmRequestType = kClassInterfaceIn,
      .bNotification = fidl::ToUnderlying(fdescriptor::CdcNotification::kNetworkConnection),
      .wValue = static_cast<uint16_t>(online ? 1 : 0),
      .wIndex = 0,
      .wLength = 0,
  };
  bool completed = false;
  driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    completed = env.usb_fidl_server().Endpoint(kTestIntEpAddr).CompleteNext(ZX_OK, ToBytes(notif));
  });
  ASSERT_TRUE(completed);

  RunUntilEvent(driver_test,
                [&] { return GetTotalQueuedCount(driver_test, kTestIntEpAddr) == prev_total + 1; });
}

ethernet_ifc_protocol_t StatusHistoryEthernetIfc(std::vector<uint32_t>* status_history) {
  static constexpr ethernet_ifc_protocol_ops_t kStatusHistoryOps = {
      .status = [](void* ctx, uint32_t status) {
        static_cast<std::vector<uint32_t>*>(ctx)->push_back(status);
      },
      .recv = [](void* ctx, const uint8_t* data_buffer, size_t data_size, uint32_t flags) {},
  };
  return {.ops = &kStatusHistoryOps, .ctx = status_history};
}

ethernet_ifc_protocol_t NoOpEthernetIfc() {
  static constexpr ethernet_ifc_protocol_ops_t kNoOpIfcOps = {
      .status = [](void* ctx, uint32_t status) {},
      .recv = [](void* ctx, const uint8_t* data_buffer, size_t data_size, uint32_t flags) {},
  };
  return {.ops = &kNoOpIfcOps, .ctx = nullptr};
}

ethernet_ifc_protocol_t RecordingEthernetIfc(RecordedEthernetIfcState* state) {
  static constexpr ethernet_ifc_protocol_ops_t kRecordingOps = {
      .status = [](void* ctx, uint32_t status) {
        static_cast<RecordedEthernetIfcState*>(ctx)->status_history.push_back(status);
      },
      .recv = [](void* ctx, const uint8_t* data_buffer, size_t data_size, uint32_t flags) {
        static_cast<RecordedEthernetIfcState*>(ctx)->received_frames.emplace_back(
            data_buffer, data_buffer + data_size);
      },
  };
  return {.ops = &kRecordingOps, .ctx = state};
}

void StartNoOpEthernet(usb_cdc_ecm::UsbCdcEcm* drv, ethernet_info_t* info_out) {
  ASSERT_OK(drv->EthernetImplQuery(0, info_out));
  ASSERT_GE(info_out->netbuf_size, sizeof(ethernet_netbuf_t));
  ethernet_ifc_protocol_t ifc = NoOpEthernetIfc();
  ASSERT_OK(drv->EthernetImplStart(&ifc));
}

void QueueTestTxFrame(usb_cdc_ecm::UsbCdcEcm* drv, size_t netbuf_size, TestTxFrame* frame,
                      const uint8_t* data, size_t len, ethernet_impl_queue_tx_callback cb,
                      void* cookie) {
  EXPECT_GE(netbuf_size, sizeof(ethernet_netbuf_t));
  if (netbuf_size < sizeof(ethernet_netbuf_t)) {
    return;
  }
  frame->status.reset();
  frame->storage.assign(netbuf_size, 0);
  auto* netbuf = reinterpret_cast<ethernet_netbuf_t*>(frame->storage.data());
  netbuf->data_buffer = data;
  netbuf->data_size = len;
  ZX_ASSERT(cb != nullptr || cookie == nullptr);
  drv->EthernetImplQueueTx(0, netbuf, cb != nullptr ? cb : RecordTxStatusCallback,
                           cookie != nullptr ? cookie : &frame->status);
}

void UsbCdcEcmDriverTest::SetUp() {
  ASSERT_OK(driver_test_.StartDriver().status_value());
  driver_started_ = true;
  // Wait for Start()'s initial interrupt request to arrive on the FIDL endpoint server.
  RunUntilEvent(driver_test_, [&] { return QueuedCount(kTestIntEpAddr) == 1u; });
}

void UsbCdcEcmDriverTest::TearDown() {
  SetOnControlOut(nullptr);
  SetControlOutStatus(ZX_OK);
  if (driver_started_) {
    ASSERT_OK(StopDriver().status_value());
  }
}

size_t UsbCdcEcmDriverTest::QueuedCount(uint8_t ep_addr) {
  return GetQueuedCount(driver_test_, ep_addr);
}

size_t UsbCdcEcmDriverTest::TotalQueuedCount(uint8_t ep_addr) {
  return GetTotalQueuedCount(driver_test_, ep_addr);
}

size_t UsbCdcEcmDriverTest::CancelAllCount(uint8_t ep_addr) {
  return GetCancelAllCount(driver_test_, ep_addr);
}

size_t UsbCdcEcmDriverTest::AutoCompleteCount(uint8_t ep_addr) {
  return GetAutoCompleteCount(driver_test_, ep_addr);
}

size_t UsbCdcEcmDriverTest::ResetEndpointCount(uint8_t ep_addr) {
  return GetResetEndpointCount(driver_test_, ep_addr);
}

uint16_t UsbCdcEcmDriverTest::LastPacketFilter() {
  uint16_t filter = 0;
  driver_test_.RunInEnvironmentTypeContext(
      [&](UsbCdcEcmTestEnvironment& env) { filter = env.usb_fidl_server().last_packet_filter(); });
  return filter;
}

void UsbCdcEcmDriverTest::SetControlOutStatus(zx_status_t status) {
  driver_test_.RunInEnvironmentTypeContext(
      [&](UsbCdcEcmTestEnvironment& env) { env.usb_fidl_server().set_control_out_status(status); });
}

void UsbCdcEcmDriverTest::SetControlOutStatuses(std::initializer_list<zx_status_t> statuses) {
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    env.usb_fidl_server().set_control_out_statuses(statuses);
  });
}

void UsbCdcEcmDriverTest::SetOnControlOut(
    std::function<void(uint8_t, uint16_t, fit::callback<void()>)> cb) {
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    env.usb_fidl_server().set_on_control_out(std::move(cb));
  });
}

void UsbCdcEcmDriverTest::SetResetEndpointStatus(zx_status_t status) {
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    env.usb_fidl_server().set_reset_endpoint_status(status);
  });
}

void UsbCdcEcmDriverTest::SetAutoCompleteStatus(uint8_t ep_addr,
                                                std::optional<zx_status_t> status) {
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    env.usb_fidl_server().Endpoint(ep_addr).SetAutoCompleteStatus(status);
  });
}

void UsbCdcEcmDriverTest::ResetAutoCompleteCount(uint8_t ep_addr) {
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    env.usb_fidl_server().Endpoint(ep_addr).ResetAutoCompleteCount();
  });
}

bool UsbCdcEcmDriverTest::CompleteNext(uint8_t ep_addr, zx_status_t status, size_t actual) {
  bool ok = false;
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    ok = env.usb_fidl_server().Endpoint(ep_addr).CompleteNext(status, actual);
  });
  return ok;
}

bool UsbCdcEcmDriverTest::CompleteNext(uint8_t ep_addr, zx_status_t status,
                                       std::vector<uint8_t> data,
                                       std::optional<size_t> actual_override) {
  bool ok = false;
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    ok = env.usb_fidl_server().Endpoint(ep_addr).CompleteNext(status, std::move(data),
                                                              actual_override);
  });
  return ok;
}

bool UsbCdcEcmDriverTest::CompleteBatch(uint8_t ep_addr, const std::vector<CompletionSpec>& specs) {
  bool ok = false;
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    ok = env.usb_fidl_server().Endpoint(ep_addr).CompleteBatch(specs);
  });
  return ok;
}

bool UsbCdcEcmDriverTest::SendRawCompletions(uint8_t ep_addr,
                                             std::vector<fendpoint::Completion> completions) {
  bool ok = false;
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    ok = env.usb_fidl_server().Endpoint(ep_addr).SendRawCompletions(std::move(completions));
  });
  return ok;
}

zx::result<std::vector<uint8_t>> UsbCdcEcmDriverTest::ReadFrontData(uint8_t ep_addr) {
  zx::result<std::vector<uint8_t>> res = zx::error(ZX_ERR_BAD_STATE);
  driver_test_.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    res = env.usb_fidl_server().Endpoint(ep_addr).ReadFrontData();
  });
  return res;
}

void UsbCdcEcmDriverTest::SendNetworkConnection(bool online) {
  SendNetworkConnectionNotification(driver_test_, online);
}

}  // namespace usb_cdc_ecm_testing
