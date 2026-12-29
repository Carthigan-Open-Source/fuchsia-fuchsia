// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "bt_transport_usb.h"

#include <fidl/fuchsia.hardware.bluetooth/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.request/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <fuchsia/hardware/usb/cpp/banjo.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async/cpp/task.h>
#include <lib/async/dispatcher.h>
#include <lib/driver/compat/cpp/device_server.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/driver/runtime/testing/cpp/sync_helpers.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
#include <lib/sync/completion.h>
#include <lib/zx/vmo.h>

#include <atomic>
#include <deque>
#include <map>
#include <memory>
#include <mutex>
#include <optional>
#include <thread>
#include <unordered_map>
#include <vector>

#include <bind/fuchsia/cpp/bind.h>
#include <bind/fuchsia/usb/cpp/bind.h>
#include <fbl/auto_lock.h>
#include <fbl/condition_variable.h>
#include <fbl/mutex.h>
#include <gtest/gtest.h>

#include "src/devices/usb/testing/descriptor-builder/descriptor-builder.h"

namespace {
namespace fhbt = fuchsia_hardware_bluetooth;
namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace fendpoint = fuchsia_hardware_usb_endpoint;
namespace frequest = fuchsia_hardware_usb_request;
namespace fusb = fuchsia_hardware_usb;

constexpr uint16_t kVendorId = 1;
constexpr uint16_t kProductId = 2;
constexpr size_t kInterruptPacketSize = 255u;
constexpr uint16_t kScoMaxPacketSize = 255 + 3;  // payload + 3 bytes header
constexpr uint8_t kEventAndAclInterfaceNum = 0u;
constexpr uint8_t kIsocInterfaceNum = 1u;

// Fake FIDL fuchsia.hardware.usb.endpoint/Endpoint server for unit tests.
class FakeBtEndpoint : public fidl::Server<fendpoint::Endpoint> {
 public:
  void Configure(bool is_out, std::function<bool()> is_enabled_fn,
                 std::function<bool()> is_unplugged_fn, std::function<bool()> is_hanging_fn,
                 std::function<void(std::vector<uint8_t>)> on_out_packet_fn) {
    fbl::AutoLock lock(&mutex_);
    is_out_ = is_out;
    is_enabled_fn_ = std::move(is_enabled_fn);
    is_unplugged_fn_ = std::move(is_unplugged_fn);
    is_hanging_fn_ = std::move(is_hanging_fn);
    on_out_packet_fn_ = std::move(on_out_packet_fn);
  }

  void Connect(async_dispatcher_t* dispatcher, fidl::ServerEnd<fendpoint::Endpoint> server_end) {
    fbl::AutoLock lock(&mutex_);
    if (binding_ref_.has_value()) {
      binding_ref_->Unbind();
    }
    closed_ = false;
    binding_ref_.emplace(fidl::BindServer(dispatcher, std::move(server_end), this));
  }

  void CloseChannel(zx_status_t epitaph = ZX_ERR_PEER_CLOSED) {
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> binding;
    {
      fbl::AutoLock lock(&mutex_);
      closed_ = true;
      binding = std::move(binding_ref_);
      binding_ref_.reset();
      requests_.clear();
      cv_.Broadcast();
    }
    if (binding.has_value()) {
      binding->Close(epitaph);
    }
  }

  void SetRegisterVmosLimit(size_t max_vmos) {
    fbl::AutoLock lock(&mutex_);
    register_vmos_limit_ = max_vmos;
  }

  void SetCancelStatus(zx_status_t status) {
    fbl::AutoLock lock(&mutex_);
    cancel_status_ = status;
  }

  // fidl::Server<fendpoint::Endpoint> overrides.
  void GetInfo(GetInfoCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }

  void GetAlignmentInfo(GetAlignmentInfoCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }

  void RegisterVmos(RegisterVmosRequest& request, RegisterVmosCompleter::Sync& completer) override {
    fbl::AutoLock lock(&mutex_);
    std::vector<fendpoint::VmoHandle> handles;
    for (auto& info : request.vmo_ids()) {
      if (register_vmos_limit_.has_value() && vmos_.size() >= *register_vmos_limit_) {
        break;
      }
      if (!info.id().has_value() || !info.size().has_value() || *info.size() == 0) {
        continue;
      }
      zx::vmo vmo;
      if (zx::vmo::create(*info.size(), 0, &vmo) != ZX_OK) {
        continue;
      }
      zx::vmo dup;
      if (vmo.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup) != ZX_OK) {
        continue;
      }
      vmos_.emplace(*info.id(), std::move(vmo));
      fendpoint::VmoHandle handle;
      handle.id(*info.id()).vmo(std::move(dup));
      handles.push_back(std::move(handle));
    }
    completer.Reply(std::move(handles));
  }

  void UnregisterVmos(UnregisterVmosRequest& request,
                      UnregisterVmosCompleter::Sync& completer) override {
    fbl::AutoLock lock(&mutex_);
    fendpoint::EndpointUnregisterVmosResponse resp;
    for (uint64_t id : request.vmo_ids()) {
      if (vmos_.erase(id) == 0) {
        resp.failed_vmo_ids().push_back(id);
        resp.errors().push_back(ZX_ERR_NOT_FOUND);
      }
    }
    completer.Reply(std::move(resp));
  }

  void QueueRequests(QueueRequestsRequest& request,
                     QueueRequestsCompleter::Sync& completer) override {
    std::vector<fendpoint::Completion> immediate_completions;
    std::vector<std::vector<uint8_t>> recorded_out_packets;
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> binding;

    {
      fbl::AutoLock lock(&mutex_);
      if (closed_) {
        return;
      }
      binding = binding_ref_;
      const bool unplugged = is_unplugged_fn_ && is_unplugged_fn_();
      const bool enabled = !is_enabled_fn_ || is_enabled_fn_();
      const bool hanging = is_hanging_fn_ && is_hanging_fn_();

      for (auto& req : request.req()) {
        ++total_queued_count_;
        if (unplugged) {
          fendpoint::Completion completion;
          completion.request(std::move(req)).status(ZX_ERR_IO_NOT_PRESENT).transfer_size(0);
          immediate_completions.push_back(std::move(completion));
          continue;
        }
        ZX_ASSERT(enabled);

        if (is_out_ && !hanging) {
          std::vector<uint8_t> packet = ReadRequestDataLocked(req);
          const size_t actual = packet.size();
          recorded_out_packets.push_back(std::move(packet));
          fendpoint::Completion completion;
          completion.request(std::move(req)).status(ZX_OK).transfer_size(actual);
          immediate_completions.push_back(std::move(completion));
          continue;
        }

        requests_.push_back(std::move(req));
      }
      cv_.Broadcast();
    }

    if (on_out_packet_fn_) {
      for (auto& pkt : recorded_out_packets) {
        on_out_packet_fn_(std::move(pkt));
      }
    }

    if (!immediate_completions.empty() && binding.has_value()) {
      (void)fidl::SendEvent(*binding)->OnCompletion(std::move(immediate_completions));
    }
  }

  void CancelAll(CancelAllCompleter::Sync& completer) override {
    std::vector<fendpoint::Completion> completions;
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> binding;
    zx_status_t status = ZX_OK;
    {
      fbl::AutoLock lock(&mutex_);
      ++cancel_count_;
      status = cancel_status_;
      binding = binding_ref_;
      if (status == ZX_OK) {
        for (auto& req : requests_) {
          fendpoint::Completion completion;
          completion.request(std::move(req)).status(ZX_ERR_CANCELED).transfer_size(0);
          completions.push_back(std::move(completion));
        }
        requests_.clear();
      }
      cv_.Broadcast();
    }
    if (!completions.empty() && binding.has_value()) {
      (void)fidl::SendEvent(*binding)->OnCompletion(std::move(completions));
    }
    if (status != ZX_OK) {
      completer.Reply(fit::as_error(status));
    } else {
      completer.Reply(fit::ok());
    }
  }

  void WaitForPendingRequests(size_t count = 1) {
    fbl::AutoLock lock(&mutex_);
    while (requests_.size() < count && !closed_) {
      cv_.Wait(&mutex_);
    }
  }

  void WaitForTotalQueued(size_t count) {
    fbl::AutoLock lock(&mutex_);
    while (total_queued_count_ < count && !closed_) {
      cv_.Wait(&mutex_);
    }
  }

  void WaitForCancelCount(size_t count) {
    fbl::AutoLock lock(&mutex_);
    while (cancel_count_ < count && !closed_) {
      cv_.Wait(&mutex_);
    }
  }

  size_t total_queued_count() const {
    fbl::AutoLock lock(&mutex_);
    return total_queued_count_;
  }

  size_t pending_count() const {
    fbl::AutoLock lock(&mutex_);
    return requests_.size();
  }

  int cancel_count() const {
    fbl::AutoLock lock(&mutex_);
    return static_cast<int>(cancel_count_);
  }

  bool CompleteOneIn(zx_status_t status, const std::vector<uint8_t>& data) {
    frequest::Request req;
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> binding;
    {
      fbl::AutoLock lock(&mutex_);
      while (requests_.empty() && !closed_) {
        cv_.Wait(&mutex_);
      }
      if (requests_.empty()) {
        return false;
      }
      req = std::move(requests_.front());
      requests_.pop_front();
      if (status == ZX_OK && !data.empty()) {
        WriteRequestDataLocked(req, data);
      }
      binding = binding_ref_;
    }
    if (!binding.has_value()) {
      return false;
    }
    fendpoint::Completion completion;
    completion.request(std::move(req))
        .status(status)
        .transfer_size(status == ZX_OK ? data.size() : 0);
    return SendRawCompletion(std::move(completion));
  }

  std::optional<frequest::Request> TakeOnePendingRequest() {
    fbl::AutoLock lock(&mutex_);
    while (requests_.empty() && !closed_) {
      cv_.Wait(&mutex_);
    }
    if (requests_.empty()) {
      return std::nullopt;
    }
    frequest::Request req = std::move(requests_.front());
    requests_.pop_front();
    return req;
  }

  bool CompleteHeldOutRequest(frequest::Request req) {
    std::vector<uint8_t> packet;
    {
      fbl::AutoLock lock(&mutex_);
      packet = ReadRequestDataLocked(req);
    }
    const size_t actual = packet.size();
    if (on_out_packet_fn_) {
      on_out_packet_fn_(std::move(packet));
    }
    fendpoint::Completion completion;
    completion.request(std::move(req)).status(ZX_OK).transfer_size(actual);
    return SendRawCompletion(std::move(completion));
  }

  bool CompleteOneOut() {
    std::optional<frequest::Request> req = TakeOnePendingRequest();
    if (!req.has_value()) {
      return false;
    }
    return CompleteHeldOutRequest(std::move(*req));
  }

  bool SendRawCompletion(fendpoint::Completion completion) {
    std::vector<fendpoint::Completion> completions;
    completions.push_back(std::move(completion));
    return SendBatchCompletions(std::move(completions));
  }

  bool SendBatchCompletions(std::vector<fendpoint::Completion> completions) {
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> binding;
    {
      fbl::AutoLock lock(&mutex_);
      binding = binding_ref_;
    }
    if (!binding.has_value()) {
      return false;
    }
    return fidl::SendEvent(*binding)->OnCompletion(std::move(completions)).is_ok();
  }

 private:
  std::vector<uint8_t> ReadRequestDataLocked(const frequest::Request& req) __TA_REQUIRES(mutex_) {
    std::vector<uint8_t> out;
    if (!req.data().has_value()) {
      return out;
    }
    for (const auto& region : *req.data()) {
      if (!region.vmo_id().has_value() || !region.size().has_value()) {
        continue;
      }
      const size_t size = *region.size();
      if (size == 0) {
        continue;
      }
      auto it = vmos_.find(*region.vmo_id());
      ZX_ASSERT(it != vmos_.end());
      const size_t prev = out.size();
      out.resize(prev + size);
      ZX_ASSERT(it->second.read(out.data() + prev, region.offset().value_or(0), size) == ZX_OK);
    }
    return out;
  }

  void WriteRequestDataLocked(const frequest::Request& req, const std::vector<uint8_t>& data)
      __TA_REQUIRES(mutex_) {
    ZX_ASSERT(req.data().has_value() && !req.data()->empty());
    const auto& region = req.data()->at(0);
    ZX_ASSERT(region.vmo_id().has_value());
    ZX_ASSERT(region.size().has_value() && data.size() <= *region.size());
    auto it = vmos_.find(*region.vmo_id());
    ZX_ASSERT(it != vmos_.end());
    ZX_ASSERT(it->second.write(data.data(), region.offset().value_or(0), data.size()) == ZX_OK);
  }

  mutable fbl::Mutex mutex_;
  fbl::ConditionVariable cv_;

  bool is_out_ = false;
  std::function<bool()> is_enabled_fn_;
  std::function<bool()> is_unplugged_fn_;
  std::function<bool()> is_hanging_fn_;
  std::function<void(std::vector<uint8_t>)> on_out_packet_fn_;

  bool closed_ __TA_GUARDED(mutex_) = false;
  std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> binding_ref_ __TA_GUARDED(mutex_);
  std::deque<frequest::Request> requests_ __TA_GUARDED(mutex_);
  std::unordered_map<uint64_t, zx::vmo> vmos_ __TA_GUARDED(mutex_);
  size_t total_queued_count_ __TA_GUARDED(mutex_) = 0;
  size_t cancel_count_ __TA_GUARDED(mutex_) = 0;
  std::optional<size_t> register_vmos_limit_ __TA_GUARDED(mutex_);
  zx_status_t cancel_status_ __TA_GUARDED(mutex_) = ZX_OK;
};

// FakeUsbDevice implements both ddk::UsbProtocol (control, descriptor, enable, set-interface) and
// fuchsia.hardware.usb/UsbService (ConnectToEndpoint -> FakeBtEndpoint).
class FakeUsbDevice : public ddk::UsbProtocol<FakeUsbDevice>, public fidl::Server<fusb::Usb> {
 public:
  FakeUsbDevice() : fidl_loop_(&kAsyncLoopConfigNoAttachToCurrentThread) {
    ZX_ASSERT(fidl_loop_.StartThread("fake-usb-fidl") == ZX_OK);
  }

  ~FakeUsbDevice() override { ShutdownFidl(); }

  void ShutdownFidl() {
    if (fidl_shutdown_) {
      return;
    }
    fidl_shutdown_ = true;
    sync_completion_t cleaned_up;
    const zx_status_t status = async::PostTask(fidl_loop_.dispatcher(), [this, &cleaned_up]() {
      usb_bindings_.CloseAll(ZX_ERR_PEER_CLOSED);
      sync_completion_signal(&cleaned_up);
    });
    if (status == ZX_OK) {
      sync_completion_wait(&cleaned_up, ZX_TIME_INFINITE);
    }
    fidl_loop_.Shutdown();
  }

  zx::result<> AddService(fdf::OutgoingDirectory& to_driver_vfs) {
    auto handler = fusb::UsbService::InstanceHandler({
        .device = [this](fidl::ServerEnd<fusb::Usb> server_end) {
          async::PostTask(fidl_loop_.dispatcher(),
                          [this, server_end = std::move(server_end)]() mutable {
                            usb_bindings_.AddBinding(fidl_loop_.dispatcher(), std::move(server_end),
                                                     this, fidl::kIgnoreBindingClosure);
                          });
        },
    });
    return to_driver_vfs.AddService<fusb::UsbService>(std::move(handler));
  }

  void set_device_descriptor(usb::DeviceDescriptorBuilder& dev_builder) {
    device_descriptor_data_ = dev_builder.Generate();
  }

  void set_config_descriptor(usb::ConfigurationBuilder& config_builder) {
    config_descriptor_data_ = config_builder.Generate();
  }

  void ConfigureDefaultDescriptors(bool with_sco = true,
                                   uint16_t interrupt_max_packet = kInterruptPacketSize) {
    // Configure the USB endpoint configuration from Core Spec v5.3, Vol 4, Part B, Section 2.1.1.

    // Interface 0 contains the bulk (ACL) and interrupt (HCI event) endpoints.
    // Endpoint indices are per direction (in/out).
    usb::InterfaceBuilder interface_0_builder(/*config_num=*/0);
    usb::EndpointBuilder bulk_in_endpoint_builder(
        /*config_num=*/0, fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        /*endpoint_index=*/0, /*in=*/true);
    interface_0_builder.AddEndpoint(bulk_in_endpoint_builder);
    bulk_in_addr_ = usb::EpIndexToAddress(usb::kInEndpointStart);

    usb::EndpointBuilder bulk_out_endpoint_builder(
        /*config_num=*/0, fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        /*endpoint_index=*/0, /*in=*/false);
    interface_0_builder.AddEndpoint(bulk_out_endpoint_builder);
    bulk_out_addr_ = usb::EpIndexToAddress(usb::kOutEndpointStart);

    usb::EndpointBuilder interrupt_endpoint_builder(
        /*config_num=*/0, fidl::ToUnderlying(fdescriptor::EndpointType::kInterrupt),
        /*endpoint_index=*/1, /*in=*/true);
    // The endpoint packet size must be large enough to send test packets.
    interrupt_endpoint_builder.set_max_packet_size(interrupt_max_packet);
    interface_0_builder.AddEndpoint(interrupt_endpoint_builder);
    interrupt_addr_ = usb::EpIndexToAddress(usb::kInEndpointStart + 1);

    usb::ConfigurationBuilder config_builder(/*config_num=*/0);
    config_builder.AddInterface(interface_0_builder);

    if (with_sco) {
      for (uint8_t alt_setting = 0; alt_setting < 6; alt_setting++) {
        usb::InterfaceBuilder interface_1_builder(/*config_num=*/0, alt_setting);
        usb::EndpointBuilder isoc_out_endpoint_builder(
            /*config_num=*/0, fidl::ToUnderlying(fdescriptor::EndpointType::kIsochronous),
            /*endpoint_index=*/1, /*in=*/false);
        isoc_out_endpoint_builder.set_max_packet_size(kScoMaxPacketSize);
        interface_1_builder.AddEndpoint(isoc_out_endpoint_builder);
        isoc_out_addr_ = usb::EpIndexToAddress(usb::kOutEndpointStart + 1);

        usb::EndpointBuilder isoc_in_endpoint_builder(
            /*config_num=*/0, fidl::ToUnderlying(fdescriptor::EndpointType::kIsochronous),
            /*endpoint_index=*/2, /*in=*/true);
        isoc_in_endpoint_builder.set_max_packet_size(kScoMaxPacketSize);
        interface_1_builder.AddEndpoint(isoc_in_endpoint_builder);
        isoc_in_addr_ = usb::EpIndexToAddress(usb::kInEndpointStart + 2);
        config_builder.AddInterface(interface_1_builder);
      }
    }
    set_config_descriptor(config_builder);

    usb::DeviceDescriptorBuilder dev_builder;
    dev_builder.set_vendor_id(kVendorId);
    dev_builder.set_product_id(kProductId);
    dev_builder.AddConfiguration(config_builder);
    set_device_descriptor(dev_builder);

    ConfigureFakeEndpoints();
  }

  void ConfigureFakeEndpoints() {
    if (bulk_in_addr_) {
      endpoint(*bulk_in_addr_)
          .Configure(/*is_out=*/false, [this] { return bulk_in_enabled(); },
                     [this] { return unplugged(); }, /*is_hanging_fn=*/nullptr,
                     /*on_out_packet_fn=*/nullptr);
    }
    if (bulk_out_addr_) {
      endpoint(*bulk_out_addr_)
          .Configure(/*is_out=*/true, [this] { return bulk_out_enabled(); },
                     [this] { return unplugged(); }, [this] { return hanging_acl(); },
                     [this](std::vector<uint8_t> pkt) {
                       std::scoped_lock lock(mutex_);
                       acl_packets_.push_back(std::move(pkt));
                     });
    }
    if (interrupt_addr_) {
      endpoint(*interrupt_addr_)
          .Configure(/*is_out=*/false, [this] { return interrupt_enabled(); },
                     [this] { return unplugged(); }, /*is_hanging_fn=*/nullptr,
                     /*on_out_packet_fn=*/nullptr);
    }
    if (isoc_in_addr_) {
      endpoint(*isoc_in_addr_)
          .Configure(/*is_out=*/false,
                     [this] {
                       std::scoped_lock lock(mutex_);
                       ZX_ASSERT_MSG(isoc_interface_alt_ != 0,
                                     "requests must not be sent to isoc interface with alt 0");
                       return isoc_in_enabled_;
                     },
                     [this] { return unplugged(); }, /*is_hanging_fn=*/nullptr,
                     /*on_out_packet_fn=*/nullptr);
    }
    if (isoc_out_addr_) {
      endpoint(*isoc_out_addr_)
          .Configure(/*is_out=*/true,
                     [this] {
                       std::scoped_lock lock(mutex_);
                       ZX_ASSERT_MSG(isoc_interface_alt_ != 0,
                                     "requests must not be sent to isoc interface with alt 0");
                       return isoc_out_enabled_;
                     },
                     [this] { return unplugged(); }, [this] { return hanging_sco(); },
                     [this](std::vector<uint8_t> pkt) {
                       std::scoped_lock lock(mutex_);
                       sco_packets_.push_back(std::move(pkt));
                     });
    }
  }

  FakeBtEndpoint& endpoint(uint8_t addr) {
    std::scoped_lock lock(endpoints_mutex_);
    return endpoints_[addr];
  }

  uint8_t bulk_in_addr() const { return bulk_in_addr_.value(); }
  uint8_t bulk_out_addr() const { return bulk_out_addr_.value(); }
  uint8_t interrupt_addr() const { return interrupt_addr_.value(); }
  uint8_t isoc_in_addr() const { return isoc_in_addr_.value(); }
  uint8_t isoc_out_addr() const { return isoc_out_addr_.value(); }

  void SetConnectStatus(uint8_t ep_addr, zx_status_t status) {
    std::scoped_lock lock(mutex_);
    connect_errors_[ep_addr] = status;
  }

  void SetOnConnectHandler(uint8_t ep_addr,
                           fit::function<bool(ConnectToEndpointCompleter::Sync&)> handler) {
    std::scoped_lock lock(mutex_);
    on_connect_handlers_[ep_addr] = std::move(handler);
  }

  void Unplug() {
    {
      std::scoped_lock lock(mutex_);
      unplugged_ = true;
    }
    // All requests should have completed or been canceled before unplugging the USB device.
    if (bulk_out_addr_) {
      EXPECT_EQ(endpoint(*bulk_out_addr_).pending_count(), 0u);
    }
    if (bulk_in_addr_) {
      EXPECT_EQ(endpoint(*bulk_in_addr_).pending_count(), 0u);
    }
    if (interrupt_addr_) {
      EXPECT_EQ(endpoint(*interrupt_addr_).pending_count(), 0u);
    }
    if (isoc_in_addr_) {
      EXPECT_EQ(endpoint(*isoc_in_addr_).pending_count(), 0u);
    }
    if (isoc_out_addr_) {
      EXPECT_EQ(endpoint(*isoc_out_addr_).pending_count(), 0u);
    }
  }

  // Put the usb driver into a state that ignores requests.
  void HangSco() {
    std::scoped_lock lock(mutex_);
    hanging_sco_ = true;
  }

  void UnhangSco() {
    std::scoped_lock lock(mutex_);
    hanging_sco_ = false;
  }

  void HangAcl() {
    std::scoped_lock lock(mutex_);
    hanging_acl_ = true;
  }

  void UnhangAcl() {
    std::scoped_lock lock(mutex_);
    hanging_acl_ = false;
  }

  usb_protocol_t proto() const {
    usb_protocol_t proto;
    proto.ctx = const_cast<FakeUsbDevice*>(this);
    proto.ops = const_cast<usb_protocol_ops_t*>(&usb_protocol_ops_);
    return proto;
  }

  bool unplugged() const {
    std::scoped_lock lock(mutex_);
    return unplugged_;
  }
  bool hanging_acl() const {
    std::scoped_lock lock(mutex_);
    return hanging_acl_;
  }
  bool hanging_sco() const {
    std::scoped_lock lock(mutex_);
    return hanging_sco_;
  }

  bool interrupt_enabled() const {
    std::scoped_lock lock(mutex_);
    return interrupt_enabled_;
  }

  bool bulk_in_enabled() const {
    std::scoped_lock lock(mutex_);
    return bulk_in_enabled_;
  }

  bool bulk_out_enabled() const {
    std::scoped_lock lock(mutex_);
    return bulk_out_enabled_;
  }

  bool isoc_in_enabled() const {
    std::scoped_lock lock(mutex_);
    return isoc_in_enabled_;
  }

  bool isoc_out_enabled() const {
    std::scoped_lock lock(mutex_);
    return isoc_out_enabled_;
  }

  // Command packets received from bt-transport-usb.
  std::vector<std::vector<uint8_t>> received_command_packets() const {
    std::scoped_lock lock(mutex_);
    return cmd_packets_;
  }

  // Outbound ACL packets received from bt-transport-usb.
  std::vector<std::vector<uint8_t>> received_acl_packets() const {
    std::scoped_lock lock(mutex_);
    return acl_packets_;
  }

  // Outbound SCO packets received from bt-transport-usb.
  std::vector<std::vector<uint8_t>> received_sco_packets() const {
    std::scoped_lock lock(mutex_);
    return sco_packets_;
  }

  // fidl::Server<fusb::Usb> overrides.
  void ConnectToEndpoint(ConnectToEndpointRequest& request,
                         ConnectToEndpointCompleter::Sync& completer) override {
    fit::function<bool(ConnectToEndpointCompleter::Sync&)> on_connect;
    std::optional<zx_status_t> connect_error;
    {
      std::scoped_lock lock(mutex_);
      if (auto cb_it = on_connect_handlers_.find(request.ep_addr());
          cb_it != on_connect_handlers_.end()) {
        on_connect = std::move(cb_it->second);
        on_connect_handlers_.erase(cb_it);
      }
      if (auto it = connect_errors_.find(request.ep_addr()); it != connect_errors_.end()) {
        connect_error = it->second;
      }
    }
    if (on_connect && on_connect(completer)) {
      return;
    }
    if (connect_error.has_value()) {
      completer.Reply(fit::as_error(*connect_error));
      return;
    }
    endpoint(request.ep_addr()).Connect(fidl_loop_.dispatcher(), std::move(request.ep()));
    completer.Reply(fit::ok());
  }

  void GetDeviceSpeed(GetDeviceSpeedCompleter::Sync& completer) override {
    completer.Reply(fdescriptor::UsbSpeed::kFull);
  }
  void GetDeviceId(GetDeviceIdCompleter::Sync& completer) override { completer.Reply(0); }
  void GetDeviceDescriptor(GetDeviceDescriptorCompleter::Sync& completer) override {
    completer.Reply(fdescriptor::UsbDeviceDescriptor{});
  }
  void GetConfigurationDescriptor(GetConfigurationDescriptorRequest& request,
                                  GetConfigurationDescriptorCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }
  void GetDescriptors(GetDescriptorsCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }
  void GetStringDescriptor(GetStringDescriptorRequest& request,
                           GetStringDescriptorCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }
  void GetConfiguration(GetConfigurationCompleter::Sync& completer) override { completer.Reply(0); }
  void SetConfiguration(SetConfigurationRequest& request,
                        SetConfigurationCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }
  void SetInterface(SetInterfaceRequest& request, SetInterfaceCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }
  void ControlTransfer(ControlTransferRequest& request,
                       ControlTransferCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }
  void EnableEndpoint(EnableEndpointRequest& request,
                      EnableEndpointCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }
  void ResetEndpoint(ResetEndpointRequest& request,
                     ResetEndpointCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }
  void GetCurrentFrame(GetCurrentFrameCompleter::Sync& completer) override { completer.Reply(0); }
  void GetMaxTransferSize(GetMaxTransferSizeRequest& request,
                          GetMaxTransferSizeCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }
  void handle_unknown_method(fidl::UnknownMethodMetadata<fusb::Usb> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer) override {}

  // ddk::UsbProtocol methods:
  // Called by bt-transport-usb to send command packets.
  zx_status_t UsbControlOut(uint8_t request_type, uint8_t request, uint16_t value, uint16_t index,
                            int64_t timeout, const uint8_t* write_buffer, size_t write_size) {
    ZX_ASSERT(write_buffer);
    std::vector<uint8_t> buffer_copy(write_buffer, write_buffer + write_size);
    std::scoped_lock lock(mutex_);
    cmd_packets_.push_back(std::move(buffer_copy));
    return ZX_OK;
  }

  zx_status_t UsbControlIn(uint8_t request_type, uint8_t request, uint16_t value, uint16_t index,
                           int64_t timeout, uint8_t* out_read_buffer, size_t read_size,
                           size_t* out_read_actual) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  void UsbRequestQueue(usb_request_t* usb_request,
                       const usb_request_complete_callback_t* complete_cb) {
    ADD_FAILURE() << "Legacy Banjo usb_request_queue must not be called";
  }

  usb_speed_t UsbGetSpeed() { return USB_SPEED_FULL; }

  zx_status_t UsbSetInterface(uint8_t interface_number, uint8_t alt_setting) {
    std::scoped_lock lock(mutex_);
    if (interface_number == kEventAndAclInterfaceNum) {
      ZX_ASSERT(alt_setting == 0);
      event_and_acl_interface_set_count_++;
      return ZX_OK;
    }
    if (interface_number == kIsocInterfaceNum) {
      // Endpoints must be disabled before changing the interface.
      ZX_ASSERT(!isoc_in_enabled_);
      ZX_ASSERT(!isoc_out_enabled_);
      isoc_interface_alt_ = alt_setting;
      isoc_interface_set_count_++;
      return ZX_OK;
    }
    return ZX_ERR_NOT_SUPPORTED;
  }

  uint8_t UsbGetConfiguration() { return 0; }

  zx_status_t UsbSetConfiguration(uint8_t configuration) { return ZX_ERR_NOT_SUPPORTED; }

  zx_status_t UsbEnableEndpoint(const usb_endpoint_descriptor_t* ep_desc,
                                const usb_ss_ep_comp_descriptor_t* ss_com_desc, bool enable) {
    std::scoped_lock lock(mutex_);
    if (interrupt_addr_ && interrupt_addr_.value() == ep_desc->b_endpoint_address) {
      interrupt_enabled_ = enable;
      return ZX_OK;
    }

    if (bulk_in_addr_ && bulk_in_addr_.value() == ep_desc->b_endpoint_address) {
      bulk_in_enabled_ = enable;
      return ZX_OK;
    }

    if (bulk_out_addr_ && bulk_out_addr_.value() == ep_desc->b_endpoint_address) {
      bulk_out_enabled_ = enable;
      return ZX_OK;
    }

    if (isoc_in_addr_ && isoc_in_addr_.value() == ep_desc->b_endpoint_address) {
      isoc_in_enabled_ = enable;
      return ZX_OK;
    }

    if (isoc_out_addr_ && isoc_out_addr_.value() == ep_desc->b_endpoint_address) {
      isoc_out_enabled_ = enable;
      return ZX_OK;
    }

    return ZX_ERR_NOT_SUPPORTED;
  }

  zx_status_t UsbResetEndpoint(uint8_t ep_address) { return ZX_ERR_NOT_SUPPORTED; }

  zx_status_t UsbResetDevice() { return ZX_ERR_NOT_SUPPORTED; }

  size_t UsbGetMaxTransferSize(uint8_t ep_address) { return 0; }

  uint32_t UsbGetDeviceId() { return 0; }
  void UsbGetDeviceDescriptor(usb_device_descriptor_t* out_desc) {
    memcpy(out_desc, device_descriptor_data_.data(), sizeof(usb_device_descriptor_t));
  }

  zx_status_t UsbGetConfigurationDescriptorLength(uint8_t configuration, size_t* out_length) {
    *out_length = config_descriptor_data_.size();
    return ZX_OK;
  }

  zx_status_t UsbGetConfigurationDescriptor(uint8_t configuration, uint8_t* out_desc_buffer,
                                            size_t desc_size, size_t* out_desc_actual) {
    if (desc_size != config_descriptor_data_.size()) {
      return ZX_ERR_INVALID_ARGS;
    }
    memcpy(out_desc_buffer, config_descriptor_data_.data(), config_descriptor_data_.size());
    *out_desc_actual = config_descriptor_data_.size();
    return ZX_OK;
  }

  size_t UsbGetDescriptorsLength() { return device_descriptor_data_.size(); }

  void UsbGetDescriptors(uint8_t* out_descs_buffer, size_t descs_size, size_t* out_descs_actual) {
    ZX_ASSERT(descs_size == device_descriptor_data_.size());
    memcpy(out_descs_buffer, device_descriptor_data_.data(), descs_size);
  }

  zx_status_t UsbGetStringDescriptor(uint8_t desc_id, uint16_t lang_id, uint16_t* out_lang_id,
                                     uint8_t* out_string_buffer, size_t string_size,
                                     size_t* out_string_actual) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  zx_status_t UsbCancelAll(uint8_t ep_address) {
    ADD_FAILURE() << "Legacy Banjo usb_cancel_all must not be called";
    return ZX_ERR_NOT_SUPPORTED;
  }

  uint64_t UsbGetCurrentFrame() { return 0; }

  size_t UsbGetRequestSize() {
    ADD_FAILURE() << "Legacy Banjo usb_get_request_size must not be called";
    return 0;
  }

  void StallOneBulkInRequest() {
    ASSERT_TRUE(
        CompleteInAndWait(*bulk_in_addr_, ZX_ERR_IO_INVALID, {}, /*wait_for_requeue=*/true));
  }

  bool FailOneBulkInRequest(zx_status_t status) {
    return endpoint(*bulk_in_addr_).CompleteOneIn(status, {});
  }

  void StallOneIsocInRequest() {
    ASSERT_TRUE(
        CompleteInAndWait(*isoc_in_addr_, ZX_ERR_IO_INVALID, {}, /*wait_for_requeue=*/true));
  }

  // Sends 1 ACL data packet and waits for the driver to re-queue its buffer (causal barrier
  // ensuring PostToDispatcher has already executed).
  bool SendOneBulkInResponse(const std::vector<uint8_t>& buffer, bool wait_for_requeue = true) {
    return CompleteInAndWait(*bulk_in_addr_, ZX_OK, buffer, wait_for_requeue);
  }

  bool CompleteOneBulkOutRequest() { return endpoint(*bulk_out_addr_).CompleteOneOut(); }

  std::optional<frequest::Request> TakeOneIsocOutRequest() {
    return endpoint(*isoc_out_addr_).TakeOnePendingRequest();
  }

  void CompleteIsocOutRequest(frequest::Request req) {
    EXPECT_TRUE(endpoint(*isoc_out_addr_).CompleteHeldOutRequest(std::move(req)));
  }

  bool CompleteOneIsocOutRequest() { return endpoint(*isoc_out_addr_).CompleteOneOut(); }

  // Sends 1 SCO data packet and optionally waits for re-queue.
  bool SendOneIsocInResponse(const std::vector<uint8_t>& buffer, bool wait_for_requeue = true) {
    return CompleteInAndWait(*isoc_in_addr_, ZX_OK, buffer, wait_for_requeue);
  }

  // Sends 1 HCI event chunk and optionally waits for re-queue.
  // The first event chunk buffer should be at least 2 bytes, and must specify an accurate
  // parameter_total_size (second byte).
  bool SendHciEvent(const std::vector<uint8_t>& buffer, bool wait_for_requeue = true) {
    return CompleteInAndWait(*interrupt_addr_, ZX_OK, buffer, wait_for_requeue);
  }

  uint8_t isoc_interface_alt() {
    std::scoped_lock lock(mutex_);
    return isoc_interface_alt_;
  }

  int isoc_interface_set_count() {
    std::scoped_lock lock(mutex_);
    return isoc_interface_set_count_;
  }

 private:
  bool CompleteInAndWait(uint8_t ep_addr, zx_status_t status, const std::vector<uint8_t>& buffer,
                         bool wait_for_requeue) {
    FakeBtEndpoint& ep = endpoint(ep_addr);
    ep.WaitForPendingRequests();
    const size_t before = ep.total_queued_count();
    if (!ep.CompleteOneIn(status, buffer)) {
      return false;
    }
    if (wait_for_requeue) {
      ep.WaitForTotalQueued(before + 1);
    }
    return true;
  }

  async::Loop fidl_loop_;
  bool fidl_shutdown_ = false;
  fidl::ServerBindingGroup<fusb::Usb> usb_bindings_;

  mutable std::mutex endpoints_mutex_;
  std::map<uint8_t, FakeBtEndpoint> endpoints_ __TA_GUARDED(endpoints_mutex_);

  mutable std::mutex mutex_;
  std::map<uint8_t, zx_status_t> connect_errors_ __TA_GUARDED(mutex_);
  std::map<uint8_t, fit::function<bool(ConnectToEndpointCompleter::Sync&)>> on_connect_handlers_
      __TA_GUARDED(mutex_);

  bool unplugged_ = false;
  bool hanging_sco_ = false;
  bool hanging_acl_ = false;

  std::vector<std::vector<uint8_t>> cmd_packets_;
  std::vector<std::vector<uint8_t>> acl_packets_;
  std::vector<std::vector<uint8_t>> sco_packets_;

  std::vector<uint8_t> device_descriptor_data_;
  std::vector<uint8_t> config_descriptor_data_;
  std::optional<uint8_t> bulk_in_addr_;
  bool bulk_in_enabled_ = false;
  std::optional<uint8_t> bulk_out_addr_;
  bool bulk_out_enabled_ = false;
  std::optional<uint8_t> isoc_out_addr_;
  bool isoc_out_enabled_ = false;
  std::optional<uint8_t> isoc_in_addr_;
  bool isoc_in_enabled_ = false;
  std::optional<uint8_t> interrupt_addr_;
  bool interrupt_enabled_ = false;
  uint8_t isoc_interface_alt_ = 0;
  int isoc_interface_set_count_ = 0;
  int event_and_acl_interface_set_count_ = 0;
};

class TestEnvironment : public fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    compat::DeviceServer::BanjoConfig banjo_config{.default_proto_id = ZX_PROTOCOL_USB};
    banjo_config.callbacks[ZX_PROTOCOL_USB] = [this]() {
      return compat::DeviceServer::GenericProtocol{.ops = fake_usb_device_.proto().ops,
                                                   .ctx = fake_usb_device_.proto().ctx};
    };
    compat_server_.Initialize(component::kDefaultInstance, std::nullopt, std::move(banjo_config));
    if (zx_status_t status =
            compat_server_.Serve(fdf::Dispatcher::GetCurrent()->async_dispatcher(), &to_driver_vfs);
        status != ZX_OK) {
      return zx::error(status);
    }
    if (serve_usb_service_) {
      if (zx::result<> res = fake_usb_device_.AddService(to_driver_vfs); res.is_error()) {
        return res;
      }
    }
    return zx::ok();
  }

  void set_serve_usb_service(bool serve) { serve_usb_service_ = serve; }
  FakeUsbDevice& fake_usb() { return fake_usb_device_; }

 private:
  bool serve_usb_service_ = true;
  FakeUsbDevice fake_usb_device_;
  compat::DeviceServer compat_server_;
};

class FixtureConfig final {
 public:
  using DriverType = bt_transport_usb::Device;
  using EnvironmentType = TestEnvironment;
};

class BtTransportUsbTest : public ::testing::Test {
 public:
  void SetUp() override {
    driver_test().RunInEnvironmentTypeContext([this](TestEnvironment& env) {
      fake_usb_ = &env.fake_usb();
      env.fake_usb().ConfigureDefaultDescriptors();
    });

    zx::result<> result = driver_test().StartDriver();
    ASSERT_EQ(result.status_value(), ZX_OK);

    driver_test().RunInNodeContext([](fdf_testing::TestNode& node) {
      ASSERT_EQ(1u, node.children().size());
      ASSERT_EQ(1u, node.children().count("bt-transport-usb"));
    });

    driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
      EXPECT_TRUE(env.fake_usb().interrupt_enabled());
      EXPECT_TRUE(env.fake_usb().bulk_in_enabled());
      EXPECT_TRUE(env.fake_usb().bulk_out_enabled());
      EXPECT_FALSE(env.fake_usb().isoc_in_enabled());
      EXPECT_FALSE(env.fake_usb().isoc_out_enabled());
    });
  }

  void TearDown() override {
    RunLoopUntilIdle();

    if (!driver_stopped_) {
      zx::result<> result = StopDriver();
      EXPECT_EQ(result.status_value(), ZX_OK);
    }

    driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
      EXPECT_FALSE(env.fake_usb().interrupt_enabled());
      EXPECT_FALSE(env.fake_usb().bulk_in_enabled());
      EXPECT_FALSE(env.fake_usb().bulk_out_enabled());
      EXPECT_FALSE(env.fake_usb().isoc_in_enabled());
      EXPECT_FALSE(env.fake_usb().isoc_out_enabled());
      env.fake_usb().Unplug();
    });
  }

  zx::result<> StopDriver() {
    driver_stopped_ = true;
    return driver_test_.StopDriver();
  }

  bool NodeRemoved() {
    return !driver_test().RunInNodeContext<bool>(
        [](fdf_testing::TestNode& node) { return node.HasNode(); });
  }

  void RunUntil(fit::function<bool()> predicate) {
    driver_test().runtime().RunUntil(std::move(predicate));
  }

  FakeUsbDevice* fake_usb() { return fake_usb_; }

  async_dispatcher_t* dispatcher() { return fdf::Dispatcher::GetCurrent()->async_dispatcher(); }

  void RunLoopUntilIdle() { driver_test().runtime().RunUntilIdle(); }

  fdf_testing::ForegroundDriverTest<FixtureConfig>& driver_test() { return driver_test_; }

 private:
  fdf_testing::ForegroundDriverTest<FixtureConfig> driver_test_;
  FakeUsbDevice* fake_usb_ = nullptr;
  bool driver_stopped_ = false;
};

class BtTransportUsbHciTransportProtocolTest
    : public BtTransportUsbTest,
      public fidl::AsyncEventHandler<fhbt::Snoop>,
      public fidl::WireAsyncEventHandler<fhbt::HciTransport>,
      public fidl::WireAsyncEventHandler<fhbt::ScoConnection> {
 public:
  void SetUp() override {
    BtTransportUsbTest::SetUp();
    // Open HciTransport protocol.
    zx::result<fidl::ClientEnd<fhbt::HciTransport>> hci_transport_client_end =
        driver_test().Connect<fhbt::HciService::HciTransport>();
    ASSERT_TRUE(hci_transport_client_end.is_ok());
    hci_transport_client_.Bind(std::move(*hci_transport_client_end), dispatcher(), this);

    zx::result<fidl::ClientEnd<fhbt::Snoop>> snoop_client_end =
        driver_test().Connect<fhbt::HciService::Snoop>();
    ASSERT_TRUE(snoop_client_end.is_ok());
    snoop_client_.Bind(std::move(*snoop_client_end), dispatcher(), this);

    RunLoopUntilIdle();
  }

  void SetAckSnoop(bool ack_snoop) { ack_snoop_ = ack_snoop; }

  void AckSnoop() {
    // Acknowledge the snoop packet with |current_snoop_seq_|.
    fit::result<fidl::OneWayError> result = snoop_client_->AcknowledgePackets(current_snoop_seq_);
    ASSERT_FALSE(result.is_error());
  }

  // fhbt::Snoop request handlers
  void OnObservePacket(
      ::fidl::Event<::fuchsia_hardware_bluetooth::Snoop::OnObservePacket>& event) override {
    ASSERT_TRUE(event.sequence().has_value());
    ASSERT_TRUE(event.direction().has_value());
    ASSERT_TRUE(event.packet().has_value());

    current_snoop_seq_ = event.sequence().value();

    if (event.direction().value() == fhbt::PacketDirection::kHostToController) {
      switch (event.packet()->Which()) {
        case fhbt::SnoopPacket::Tag::kAcl:
          snoop_sent_acl_packets_.push_back(event.packet()->acl().value());
          break;
        case fhbt::SnoopPacket::Tag::kCommand:
          snoop_sent_command_packets_.push_back(event.packet()->command().value());
          break;
        case fhbt::SnoopPacket::Tag::kSco:
          snoop_sent_sco_packets_.push_back(event.packet()->sco().value());
          break;
        case fhbt::SnoopPacket::Tag::kIso:
          // No Iso data should be sent.
          FAIL();
        default:
          // Unknown packet type sent.
          FAIL();
      };
    } else if (event.direction().value() == fhbt::PacketDirection::kControllerToHost) {
      switch (event.packet()->Which()) {
        case fhbt::SnoopPacket::Tag::kEvent:
          snoop_received_event_packets_.push_back(event.packet()->event().value());
          break;
        case fhbt::SnoopPacket::Tag::kAcl:
          snoop_received_acl_packets_.push_back(event.packet()->acl().value());
          break;
        case fhbt::SnoopPacket::Tag::kSco:
          snoop_received_sco_packets_.push_back(event.packet()->sco().value());
          break;
        case fhbt::SnoopPacket::Tag::kIso:
          // No Iso data should be received.
          FAIL();
        default:
          // Unknown packet type received.
          FAIL();
      };
    }

    if (ack_snoop_) {
      AckSnoop();
    }
  }

  void OnDroppedPackets(
      ::fidl::Event<::fuchsia_hardware_bluetooth::Snoop::OnDroppedPackets>&) override {
    // Do nothing, the driver shouldn't drop any packet for now.
    FAIL();
  }

  void handle_unknown_event(::fidl::UnknownEventMetadata<fhbt::Snoop> metadata) override {
    // Shouldn't receive unknown event from fhbt::Snoop protocol.
    FAIL();
  }

  // fhbt::HciTransport event handler overrides
  void OnReceive(fhbt::wire::ReceivedPacket* packet) override {
    std::vector<uint8_t> received;
    switch (packet->Which()) {
      case fhbt::wire::ReceivedPacket::Tag::kEvent:
        received.assign(packet->event().get().begin(), packet->event().get().end());
        received_event_packets_.push_back(received);
        break;
      case fhbt::wire::ReceivedPacket::Tag::kAcl:
        received.assign(packet->acl().get().begin(), packet->acl().get().end());
        received_acl_packets_.push_back(received);
        break;
      case fhbt::wire::ReceivedPacket::Tag::kIso:
        // No Iso data should be received.
        FAIL();
      default:
        // Unknown packet type received.
        FAIL();
    }
  }

  void handle_unknown_event(fidl::UnknownEventMetadata<fhbt::HciTransport> metadata) override {
    FAIL();
  }

  void on_fidl_error(fidl::UnbindInfo error) override {}

  // fhbt::ScoConnection event handler overrides
  void OnReceive(fhbt::wire::ScoPacket* packet) override {
    std::vector<uint8_t> received;
    received.assign(packet->packet.begin(), packet->packet.end());
    received_sco_packets_.push_back(received);
  }

  void handle_unknown_event(fidl::UnknownEventMetadata<fhbt::ScoConnection> metadata) override {
    FAIL();
  }

  void ConfigureSco(fhbt::ScoCodingFormat coding_format, fhbt::ScoEncoding encoding,
                    fhbt::ScoSampleRate sample_rate) {
    fidl::Arena arena;
    auto [sco_client_end, sco_server_end] = fidl::CreateEndpoints<fhbt::ScoConnection>().value();

    auto sco_request_builder = fhbt::wire::HciTransportConfigureScoRequest::Builder(arena);
    auto configure_sco_result =
        hci_transport_client_->ConfigureSco(sco_request_builder.coding_format(coding_format)
                                                .encoding(encoding)
                                                .sample_rate(sample_rate)
                                                .connection(std::move(sco_server_end))
                                                .Build());
    ASSERT_EQ(configure_sco_result.status(), ZX_OK);

    sco_client_.emplace(std::move(sco_client_end), dispatcher(), this);
  }

  void StopScoConnection() {
    auto result = sco_client_.value()->Stop();
    ASSERT_TRUE(result.ok());
    auto client_end = sco_client_->UnbindMaybeGetEndpoint();
    sco_client_.reset();
    RunLoopUntilIdle();
  }

  const std::vector<std::vector<uint8_t>>& snoop_sent_acl_packets() const {
    return snoop_sent_acl_packets_;
  }

  const std::vector<std::vector<uint8_t>>& snoop_sent_command_packets() const {
    return snoop_sent_command_packets_;
  }

  const std::vector<std::vector<uint8_t>>& snoop_sent_sco_packets() const {
    return snoop_sent_sco_packets_;
  }

  const std::vector<std::vector<uint8_t>>& snoop_received_acl_packets() const {
    return snoop_received_acl_packets_;
  }

  const std::vector<std::vector<uint8_t>>& snoop_received_event_packets() const {
    return snoop_received_event_packets_;
  }

  const std::vector<std::vector<uint8_t>>& snoop_received_sco_packets() const {
    return snoop_received_sco_packets_;
  }

  const std::vector<std::vector<uint8_t>>& received_event_packets() const {
    return received_event_packets_;
  }

  const std::vector<std::vector<uint8_t>>& received_acl_packets() const {
    return received_acl_packets_;
  }

  const std::vector<std::vector<uint8_t>>& received_sco_packets() const {
    return received_sco_packets_;
  }

  fidl::Client<fhbt::Snoop>& snoop_client() { return snoop_client_; }

  fidl::WireClient<fhbt::HciTransport> hci_transport_client_;
  std::optional<fidl::WireClient<fhbt::ScoConnection>> sco_client_;

 private:
  fidl::Client<fhbt::Snoop> snoop_client_;

  std::vector<std::vector<uint8_t>> received_event_packets_;
  std::vector<std::vector<uint8_t>> received_acl_packets_;
  std::vector<std::vector<uint8_t>> received_sco_packets_;

  std::vector<std::vector<uint8_t>> snoop_sent_acl_packets_;
  std::vector<std::vector<uint8_t>> snoop_sent_command_packets_;
  std::vector<std::vector<uint8_t>> snoop_sent_sco_packets_;

  std::vector<std::vector<uint8_t>> snoop_received_acl_packets_;
  std::vector<std::vector<uint8_t>> snoop_received_event_packets_;
  std::vector<std::vector<uint8_t>> snoop_received_sco_packets_;

  bool ack_snoop_ = true;
  uint64_t current_snoop_seq_ = 0;
};

class BtTransportUsbBindFailureTest : public ::testing::Test {
 public:
  fdf_testing::ForegroundDriverTest<FixtureConfig>& driver_test() { return driver_test_; }
  async_dispatcher_t* dispatcher() { return fdf::Dispatcher::GetCurrent()->async_dispatcher(); }
  void RunLoopUntilIdle() { driver_test().runtime().RunUntilIdle(); }

 private:
  fdf_testing::ForegroundDriverTest<FixtureConfig> driver_test_;
};

// This tests the test fixture setup and teardown.
TEST_F(BtTransportUsbTest, Lifecycle) {}

TEST_F(BtTransportUsbTest, IgnoresStalledRequest) {
  fake_usb()->StallOneBulkInRequest();
  RunLoopUntilIdle();
  driver_test().RunInNodeContext([](fdf_testing::TestNode& node) {
    EXPECT_TRUE(node.HasNode());
    EXPECT_EQ(node.children().count("bt-transport-usb"), 1u);
  });
}

TEST_F(BtTransportUsbTest, Name) {
  driver_test().RunInNodeContext([](fdf_testing::TestNode& node) {
    EXPECT_EQ(node.children().count("bt-transport-usb"), 1u);
  });
}

TEST_F(BtTransportUsbTest, Properties) {
  driver_test().RunInNodeContext([](fdf_testing::TestNode& node) {
    ASSERT_EQ(node.children().count("bt-transport-usb"), 1u);
    std::vector<fuchsia_driver_framework::NodeProperty2> props =
        node.children().at("bt-transport-usb").GetProperties();
    ASSERT_EQ(props.size(), 3u);
    EXPECT_EQ(props[0].key(), std::string_view(bind_fuchsia_usb::VID));
    EXPECT_EQ(props[0].value().int_value().value(), kVendorId);
    EXPECT_EQ(props[1].key(), std::string_view(bind_fuchsia_usb::PID));
    EXPECT_EQ(props[1].value().int_value().value(), kProductId);
    EXPECT_EQ(props[2].key(), std::string_view(bind_fuchsia::SERVICE));
    EXPECT_EQ(props[2].value().string_value().value(), "fuchsia.hardware.bluetooth.HciService");
  });
}

TEST_F(BtTransportUsbBindFailureTest, NoConfigurationDescriptor) {
  EXPECT_EQ(driver_test().StartDriver().status_value(), ZX_ERR_NOT_SUPPORTED);
}

TEST_F(BtTransportUsbBindFailureTest, ConfigurationDescriptorWithoutInterfaces) {
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    usb::ConfigurationBuilder config_builder(/*config_num=*/0);
    env.fake_usb().set_config_descriptor(config_builder);
    usb::DeviceDescriptorBuilder dev_builder;
    dev_builder.AddConfiguration(config_builder);
    env.fake_usb().set_device_descriptor(dev_builder);
  });

  EXPECT_EQ(driver_test().StartDriver().status_value(), ZX_ERR_NOT_SUPPORTED);
}

TEST_F(BtTransportUsbBindFailureTest, ConfigurationDescriptorWithIncorrectNumberOfEndpoints) {
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    usb::InterfaceBuilder interface_builder(/*config_num=*/0);
    usb::EndpointBuilder interrupt_endpoint_builder(
        /*config_num=*/0, fidl::ToUnderlying(fdescriptor::EndpointType::kInterrupt),
        /*endpoint_index=*/1, /*in=*/true);
    interface_builder.AddEndpoint(interrupt_endpoint_builder);
    usb::ConfigurationBuilder config_builder(/*config_num=*/0);
    config_builder.AddInterface(interface_builder);
    env.fake_usb().set_config_descriptor(config_builder);
    usb::DeviceDescriptorBuilder dev_builder;
    dev_builder.AddConfiguration(config_builder);
    env.fake_usb().set_device_descriptor(dev_builder);
  });

  EXPECT_EQ(driver_test().StartDriver().status_value(), ZX_ERR_NOT_SUPPORTED);
}

TEST_F(BtTransportUsbBindFailureTest,
       ConfigurationDescriptorWithIncorrectEndpointTypesInInterface0) {
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    usb::InterfaceBuilder interface_0_builder(/*config_num=*/0);
    usb::EndpointBuilder interrupt_endpoint_builder(
        /*config_num=*/0, fidl::ToUnderlying(fdescriptor::EndpointType::kInterrupt),
        /*endpoint_index=*/0, /*in=*/true);
    interface_0_builder.AddEndpoint(interrupt_endpoint_builder);
    usb::EndpointBuilder bulk_in_endpoint_builder(
        /*config_num=*/0, fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        /*endpoint_index=*/1, /*in=*/true);
    interface_0_builder.AddEndpoint(bulk_in_endpoint_builder);

    // Add isoc endpoint instead of expected bulk out endpoint.
    usb::EndpointBuilder bulk_out_endpoint_builder(
        /*config_num=*/0, fidl::ToUnderlying(fdescriptor::EndpointType::kIsochronous),
        /*endpoint_index=*/0, /*in=*/false);
    interface_0_builder.AddEndpoint(bulk_out_endpoint_builder);

    usb::ConfigurationBuilder config_builder(/*config_num=*/0);
    config_builder.AddInterface(interface_0_builder);
    env.fake_usb().set_config_descriptor(config_builder);

    usb::DeviceDescriptorBuilder dev_builder;
    dev_builder.AddConfiguration(config_builder);
    env.fake_usb().set_device_descriptor(dev_builder);
  });

  EXPECT_EQ(driver_test().StartDriver().status_value(), ZX_ERR_NOT_SUPPORTED);
}

TEST_F(BtTransportUsbBindFailureTest, BindFailsWhenInterruptMaxPacketSizeZero) {
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.fake_usb().ConfigureDefaultDescriptors(/*with_sco=*/true, /*interrupt_max_packet=*/0);
  });

  EXPECT_EQ(driver_test().StartDriver().status_value(), ZX_ERR_NOT_SUPPORTED);
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    EXPECT_FALSE(env.fake_usb().interrupt_enabled());
    EXPECT_FALSE(env.fake_usb().bulk_in_enabled());
    EXPECT_FALSE(env.fake_usb().bulk_out_enabled());
  });
}

TEST_F(BtTransportUsbBindFailureTest, BindFailsWhenUsbServiceMissing) {
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.set_serve_usb_service(false);
    env.fake_usb().ConfigureDefaultDescriptors();
  });

  EXPECT_NE(driver_test().StartDriver().status_value(), ZX_OK);
  driver_test().RunInNodeContext(
      [](fdf_testing::TestNode& node) { EXPECT_TRUE(node.children().empty()); });
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    EXPECT_FALSE(env.fake_usb().interrupt_enabled());
    EXPECT_FALSE(env.fake_usb().bulk_in_enabled());
    EXPECT_FALSE(env.fake_usb().bulk_out_enabled());
  });
}

TEST(BtTransportUsbBindRollbackTest, BindFailsWhenConnectToEndpointErrorsAndRollsBack) {
  auto verify_connect_failure = [&](auto get_addr) {
    fdf_testing::ForegroundDriverTest<FixtureConfig> driver_test;
    driver_test.RunInEnvironmentTypeContext([&](TestEnvironment& env) {
      env.fake_usb().ConfigureDefaultDescriptors();
      env.fake_usb().SetConnectStatus(get_addr(env.fake_usb()), ZX_ERR_IO_REFUSED);
    });

    // EndpointClient::Init maps ConnectToEndpoint FIDL domain errors to ZX_ERR_INTERNAL.
    EXPECT_EQ(driver_test.StartDriver().status_value(), ZX_ERR_INTERNAL);
    driver_test.RunInNodeContext(
        [](fdf_testing::TestNode& node) { EXPECT_TRUE(node.children().empty()); });
    driver_test.RunInEnvironmentTypeContext([](TestEnvironment& env) {
      EXPECT_FALSE(env.fake_usb().interrupt_enabled());
      EXPECT_FALSE(env.fake_usb().bulk_in_enabled());
      EXPECT_FALSE(env.fake_usb().bulk_out_enabled());
      EXPECT_FALSE(env.fake_usb().isoc_in_enabled());
      EXPECT_FALSE(env.fake_usb().isoc_out_enabled());
    });
  };

  verify_connect_failure([](const FakeUsbDevice& dev) { return dev.interrupt_addr(); });
  verify_connect_failure([](const FakeUsbDevice& dev) { return dev.bulk_in_addr(); });
  verify_connect_failure([](const FakeUsbDevice& dev) { return dev.bulk_out_addr(); });
  verify_connect_failure([](const FakeUsbDevice& dev) { return dev.isoc_out_addr(); });
  verify_connect_failure([](const FakeUsbDevice& dev) { return dev.isoc_in_addr(); });
}

TEST(BtTransportUsbBindRollbackTest, BindFailsWhenRegisterVmosShortAllocatesAndRollsBack) {
  auto verify_short_alloc = [&](auto get_addr) {
    fdf_testing::ForegroundDriverTest<FixtureConfig> driver_test;
    driver_test.RunInEnvironmentTypeContext([&](TestEnvironment& env) {
      env.fake_usb().ConfigureDefaultDescriptors();
      env.fake_usb().endpoint(get_addr(env.fake_usb())).SetRegisterVmosLimit(2);
    });

    EXPECT_EQ(driver_test.StartDriver().status_value(), ZX_ERR_NO_MEMORY);
    driver_test.RunInNodeContext(
        [](fdf_testing::TestNode& node) { EXPECT_TRUE(node.children().empty()); });
    driver_test.RunInEnvironmentTypeContext([](TestEnvironment& env) {
      EXPECT_FALSE(env.fake_usb().interrupt_enabled());
      EXPECT_FALSE(env.fake_usb().bulk_in_enabled());
      EXPECT_FALSE(env.fake_usb().bulk_out_enabled());
    });
  };

  verify_short_alloc([](const FakeUsbDevice& dev) { return dev.bulk_out_addr(); });
  verify_short_alloc([](const FakeUsbDevice& dev) { return dev.isoc_in_addr(); });
}

TEST_F(BtTransportUsbBindFailureTest, BindWithoutScoEndpointsSucceeds) {
  driver_test().RunInEnvironmentTypeContext(
      [](TestEnvironment& env) { env.fake_usb().ConfigureDefaultDescriptors(/*with_sco=*/false); });

  ASSERT_EQ(driver_test().StartDriver().status_value(), ZX_OK);
  driver_test().RunInNodeContext([](fdf_testing::TestNode& node) {
    ASSERT_EQ(node.children().count("bt-transport-usb"), 1u);
  });
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    EXPECT_TRUE(env.fake_usb().interrupt_enabled());
    EXPECT_TRUE(env.fake_usb().bulk_in_enabled());
    EXPECT_TRUE(env.fake_usb().bulk_out_enabled());
  });

  // ConfigureSco() attaches ScoConnection even when no isoc descriptors exist, then returns before
  // enabling isoc endpoints. Calling Stop() on that connection must succeed cleanly.
  zx::result<fidl::ClientEnd<fhbt::HciTransport>> hci_client_end =
      driver_test().Connect<fhbt::HciService::HciTransport>();
  ASSERT_TRUE(hci_client_end.is_ok());
  fidl::WireClient<fhbt::HciTransport> hci_client(std::move(*hci_client_end), dispatcher());

  auto [sco_client_end, sco_server_end] = fidl::CreateEndpoints<fhbt::ScoConnection>().value();
  fidl::Arena arena;
  auto builder = fhbt::wire::HciTransportConfigureScoRequest::Builder(arena);
  ASSERT_EQ(hci_client
                ->ConfigureSco(builder.coding_format(fhbt::ScoCodingFormat::kCvsd)
                                   .encoding(fhbt::ScoEncoding::kBits8)
                                   .sample_rate(fhbt::ScoSampleRate::kKhz8)
                                   .connection(std::move(sco_server_end))
                                   .Build())
                .status(),
            ZX_OK);
  fidl::WireClient<fhbt::ScoConnection> sco_client(std::move(sco_client_end), dispatcher());
  RunLoopUntilIdle();
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    EXPECT_EQ(env.fake_usb().isoc_interface_alt(), 0);
    EXPECT_FALSE(env.fake_usb().isoc_in_enabled());
    EXPECT_FALSE(env.fake_usb().isoc_out_enabled());
  });

  ASSERT_TRUE(sco_client->Stop().ok());
  RunLoopUntilIdle();
  driver_test().RunInNodeContext([](fdf_testing::TestNode& node) { EXPECT_TRUE(node.HasNode()); });

  sco_client = {};
  hci_client = {};
  ASSERT_EQ(driver_test().StopDriver().status_value(), ZX_OK);
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) { env.fake_usb().Unplug(); });
}

TEST_F(BtTransportUsbBindFailureTest, ReadIsocInterfacesRejectsMismatchedScoEndpointAddresses) {
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.fake_usb().ConfigureDefaultDescriptors(/*with_sco=*/true);

    // Replace the configuration descriptor so alt setting 1 uses different isoc endpoint addresses
    // than alt setting 0. ReadIsocInterfaces() must reject alt setting 1 and keep only alt 0.
    usb::InterfaceBuilder interface_0_builder(/*config_num=*/0);
    interface_0_builder.AddEndpoint(usb::EndpointBuilder(
        /*config_num=*/0, fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        /*endpoint_index=*/0,
        /*in=*/true));
    interface_0_builder.AddEndpoint(usb::EndpointBuilder(
        /*config_num=*/0, fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        /*endpoint_index=*/0,
        /*in=*/false));
    usb::EndpointBuilder intr_builder(/*config_num=*/0,
                                      fidl::ToUnderlying(fdescriptor::EndpointType::kInterrupt),
                                      /*endpoint_index=*/1, /*in=*/true);
    intr_builder.set_max_packet_size(kInterruptPacketSize);
    interface_0_builder.AddEndpoint(intr_builder);

    usb::ConfigurationBuilder config_builder(/*config_num=*/0);
    config_builder.AddInterface(interface_0_builder);

    usb::InterfaceBuilder isoc_alt0(/*config_num=*/0, /*alt_setting=*/0);
    usb::EndpointBuilder isoc_out0(/*config_num=*/0,
                                   fidl::ToUnderlying(fdescriptor::EndpointType::kIsochronous),
                                   /*endpoint_index=*/1, /*in=*/false);
    isoc_out0.set_max_packet_size(kScoMaxPacketSize);
    isoc_alt0.AddEndpoint(isoc_out0);
    usb::EndpointBuilder isoc_in0(/*config_num=*/0,
                                  fidl::ToUnderlying(fdescriptor::EndpointType::kIsochronous),
                                  /*endpoint_index=*/2, /*in=*/true);
    isoc_in0.set_max_packet_size(kScoMaxPacketSize);
    isoc_alt0.AddEndpoint(isoc_in0);
    config_builder.AddInterface(isoc_alt0);

    usb::InterfaceBuilder isoc_alt1(/*config_num=*/0, /*alt_setting=*/1);
    usb::EndpointBuilder isoc_out1(/*config_num=*/0,
                                   fidl::ToUnderlying(fdescriptor::EndpointType::kIsochronous),
                                   /*endpoint_index=*/3, /*in=*/false);
    isoc_out1.set_max_packet_size(kScoMaxPacketSize);
    isoc_alt1.AddEndpoint(isoc_out1);
    usb::EndpointBuilder isoc_in1(/*config_num=*/0,
                                  fidl::ToUnderlying(fdescriptor::EndpointType::kIsochronous),
                                  /*endpoint_index=*/4, /*in=*/true);
    isoc_in1.set_max_packet_size(kScoMaxPacketSize);
    isoc_alt1.AddEndpoint(isoc_in1);
    config_builder.AddInterface(isoc_alt1);

    env.fake_usb().set_config_descriptor(config_builder);
    usb::DeviceDescriptorBuilder dev_builder;
    dev_builder.set_vendor_id(kVendorId);
    dev_builder.set_product_id(kProductId);
    dev_builder.AddConfiguration(config_builder);
    env.fake_usb().set_device_descriptor(dev_builder);
  });

  ASSERT_EQ(driver_test().StartDriver().status_value(), ZX_OK);

  zx::result<fidl::ClientEnd<fhbt::HciTransport>> hci_client_end =
      driver_test().Connect<fhbt::HciService::HciTransport>();
  ASSERT_TRUE(hci_client_end.is_ok());
  fidl::WireClient<fhbt::HciTransport> hci_client(std::move(*hci_client_end), dispatcher());

  auto [sco_client_end, sco_server_end] = fidl::CreateEndpoints<fhbt::ScoConnection>().value();
  fidl::Arena arena;
  auto builder = fhbt::wire::HciTransportConfigureScoRequest::Builder(arena);
  ASSERT_EQ(hci_client
                ->ConfigureSco(builder.coding_format(fhbt::ScoCodingFormat::kCvsd)
                                   .encoding(fhbt::ScoEncoding::kBits8)
                                   .sample_rate(fhbt::ScoSampleRate::kKhz8)
                                   .connection(std::move(sco_server_end))
                                   .Build())
                .status(),
            ZX_OK);
  RunLoopUntilIdle();

  // Alt setting 1 was discarded due to mismatched endpoint addresses, so SCO stays inactive.
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    EXPECT_EQ(env.fake_usb().isoc_interface_alt(), 0);
    EXPECT_FALSE(env.fake_usb().isoc_in_enabled());
    EXPECT_FALSE(env.fake_usb().isoc_out_enabled());
  });

  hci_client = {};
  ASSERT_EQ(driver_test().StopDriver().status_value(), ZX_OK);
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) { env.fake_usb().Unplug(); });
}

TEST_F(BtTransportUsbBindFailureTest, BindRollbackDropsPendingUnbindTask) {
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.fake_usb().ConfigureDefaultDescriptors();
    // Close the already-initialized interrupt endpoint while Start() proceeds to bulk_in, then
    // fail bulk_out so Start() rolls back and destroys Device while any posted OnEndpointUnbind
    // task is still queued on the driver dispatcher.
    FakeUsbDevice* fake_usb = &env.fake_usb();
    fake_usb->SetOnConnectHandler(
        fake_usb->bulk_in_addr(),
        [fake_usb](fidl::Server<fusb::Usb>::ConnectToEndpointCompleter::Sync&) {
          fake_usb->endpoint(fake_usb->interrupt_addr()).CloseChannel(ZX_ERR_PEER_CLOSED);
          return false;
        });
    fake_usb->SetConnectStatus(fake_usb->bulk_out_addr(), ZX_ERR_INTERNAL);
  });

  ASSERT_EQ(driver_test().StartDriver().status_value(), ZX_ERR_INTERNAL);
  driver_test().RunInNodeContext(
      [](fdf_testing::TestNode& node) { EXPECT_TRUE(node.children().empty()); });
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    EXPECT_FALSE(env.fake_usb().interrupt_enabled());
    EXPECT_FALSE(env.fake_usb().bulk_in_enabled());
    EXPECT_FALSE(env.fake_usb().bulk_out_enabled());
  });

  // Pumping the dispatcher after Device destruction must safely drop any queued unbind task.
  RunLoopUntilIdle();
}

TEST_F(BtTransportUsbHciTransportProtocolTest, ReceiveManySmallHciEvents) {
  std::vector<uint8_t> kEventBuffer = {
      0x01,  // arbitrary event code
      0x01,  // parameter_total_size
      0x02   // arbitrary parameter
  };
  const int kNumEvents = 50;

  for (int i = 0; i < kNumEvents; i++) {
    ASSERT_TRUE(fake_usb()->SendHciEvent(kEventBuffer));
    RunLoopUntilIdle();
  }

  ASSERT_EQ(received_event_packets().size(), static_cast<size_t>(kNumEvents));
  for (const std::vector<uint8_t>& event : received_event_packets()) {
    EXPECT_EQ(event, kEventBuffer);
  }

  auto packets = snoop_received_event_packets();
  ASSERT_EQ(packets.size(), static_cast<size_t>(kNumEvents));
  for (const std::vector<uint8_t>& packet : packets) {
    EXPECT_EQ(packet, kEventBuffer);
  }
}

TEST_F(BtTransportUsbHciTransportProtocolTest, DropSnoopPackets) {
  SetAckSnoop(false);
  std::vector<uint8_t> kEventBuffer = {
      0x01,  // arbitrary event code
      0x01,  // parameter_total_size
      0x02   // arbitrary parameter
  };

  // If the test doesn't ack the snoop sequence until the total sent snoop packet number reaches
  // this limit, the driver will start dropping packets. i.e. The driver will drop the 22nd snoop
  // packet.
  const size_t kSnoopPacketLimit = 21;

  for (size_t i = 0; i < kSnoopPacketLimit + 1; i++) {
    ASSERT_TRUE(fake_usb()->SendHciEvent(kEventBuffer));
    RunLoopUntilIdle();
  }

  auto packets = snoop_received_event_packets();
  // Test will only receive |kSnoopPacketLimit| of packet after |kSnoopPacketLimit + 1| packets have
  // been sent.
  ASSERT_EQ(packets.size(), kSnoopPacketLimit);

  // The acked sequence number will catch up in the driver and it resumes sending snoop packets
  // again.
  AckSnoop();
  RunLoopUntilIdle();

  ASSERT_TRUE(fake_usb()->SendHciEvent(kEventBuffer));
  RunLoopUntilIdle();
  packets = snoop_received_event_packets();
  ASSERT_EQ(packets.size(), kSnoopPacketLimit + 1);
}

TEST_F(BtTransportUsbHciTransportProtocolTest, ReceiveManyHciEventsSplitIntoTwoResponses) {
  const std::vector<uint8_t> kEventBuffer = {
      0x01,  // event code
      0x02,  // parameter_total_size
      0x03,  // arbitrary parameter
      0x04   // arbitrary parameter
  };
  const std::vector<uint8_t> kPart1(kEventBuffer.begin(), kEventBuffer.begin() + 3);
  const std::vector<uint8_t> kPart2(kEventBuffer.begin() + 3, kEventBuffer.end());

  const int kNumEvents = 50;
  for (int i = 0; i < kNumEvents; i++) {
    EXPECT_TRUE(fake_usb()->SendHciEvent(kPart1));
    EXPECT_TRUE(fake_usb()->SendHciEvent(kPart2));
    RunLoopUntilIdle();
  }

  ASSERT_EQ(received_event_packets().size(), static_cast<size_t>(kNumEvents));
  for (const std::vector<uint8_t>& event : received_event_packets()) {
    EXPECT_EQ(event, kEventBuffer);
  }

  auto packets = snoop_received_event_packets();
  ASSERT_EQ(packets.size(), static_cast<size_t>(kNumEvents));
  for (const std::vector<uint8_t>& packet : packets) {
    EXPECT_EQ(packet, kEventBuffer);
  }
}

TEST_F(BtTransportUsbHciTransportProtocolTest, EventBufferOverflowRecyclesRequest) {
  // First send an incomplete event chunk declaring parameter_total_size = 255 (257-byte event).
  std::vector<uint8_t> partial(200, 0xAA);
  partial[0] = 0x01;
  partial[1] = 255;
  ASSERT_TRUE(fake_usb()->SendHciEvent(partial));

  // Sending another 200-byte chunk exceeds sizeof(event_buffer_) (257). The driver must reset the
  // accumulator and recycle the request back into the pool.
  std::vector<uint8_t> overflow_chunk(200, 0xBB);
  ASSERT_TRUE(fake_usb()->SendHciEvent(overflow_chunk));
  RunLoopUntilIdle();
  EXPECT_FALSE(NodeRemoved());

  // Confirm subsequent valid HCI events are still delivered normally.
  const std::vector<uint8_t> kValidEvent = {0x02, 0x01, 0x42};
  ASSERT_TRUE(fake_usb()->SendHciEvent(kValidEvent));
  RunLoopUntilIdle();
  ASSERT_EQ(received_event_packets().size(), 1u);
  EXPECT_EQ(received_event_packets()[0], kValidEvent);
}

TEST_F(BtTransportUsbHciTransportProtocolTest, ReceivePackedHciEventsInSingleInterruptTransfer) {
  const std::vector<uint8_t> kEvent1 = {0x0E, 0x02, 0xAA, 0xBB};
  const std::vector<uint8_t> kEvent2 = {0x13, 0x01, 0xCC};
  const std::vector<uint8_t> kEvent3 = {0x05, 0x02, 0xDD, 0xEE};

  // Deliver two full events plus the leading 1 byte of a third event in one interrupt transfer,
  // followed by the remainder of the third event in a second transfer.
  std::vector<uint8_t> transfer1;
  transfer1.insert(transfer1.end(), kEvent1.begin(), kEvent1.end());
  transfer1.insert(transfer1.end(), kEvent2.begin(), kEvent2.end());
  transfer1.push_back(kEvent3[0]);
  const std::vector<uint8_t> transfer2(kEvent3.begin() + 1, kEvent3.end());

  ASSERT_TRUE(fake_usb()->SendHciEvent(transfer1));
  ASSERT_TRUE(fake_usb()->SendHciEvent(transfer2));
  RunLoopUntilIdle();

  ASSERT_EQ(received_event_packets().size(), 3u);
  EXPECT_EQ(received_event_packets()[0], kEvent1);
  EXPECT_EQ(received_event_packets()[1], kEvent2);
  EXPECT_EQ(received_event_packets()[2], kEvent3);

  const auto& snoop = snoop_received_event_packets();
  ASSERT_EQ(snoop.size(), 3u);
  EXPECT_EQ(snoop[0], kEvent1);
  EXPECT_EQ(snoop[1], kEvent2);
  EXPECT_EQ(snoop[2], kEvent3);
}

TEST_F(BtTransportUsbHciTransportProtocolTest, SendHciCommands) {
  fidl::Arena arena;
  std::vector<uint8_t> kCmd0 = {
      0x00,  // arbitrary payload
  };

  {
    auto packet_view = fidl::VectorView<uint8_t>::FromExternal(kCmd0);
    hci_transport_client_->Send(fhbt::wire::SentPacket::WithCommand(arena, packet_view))
        .Then([](fidl::WireUnownedResult<fhbt::HciTransport::Send>& result) {
          ASSERT_TRUE(result.ok());
        });
  }

  std::vector<uint8_t> kCmd1 = {
      0x01,  // arbitrary payload (longer than before)
      0xC0,
      0xDE,
  };

  {
    auto packet_view = fidl::VectorView<uint8_t>::FromExternal(kCmd1);
    hci_transport_client_->Send(fhbt::wire::SentPacket::WithCommand(arena, packet_view))
        .Then([](fidl::WireUnownedResult<fhbt::HciTransport::Send>& result) {
          ASSERT_TRUE(result.ok());
        });
  }

  RunLoopUntilIdle();
  std::vector<std::vector<uint8_t>> cmd_packets = fake_usb()->received_command_packets();
  ASSERT_EQ(cmd_packets.size(), 2u);
  EXPECT_EQ(cmd_packets[0], kCmd0);
  EXPECT_EQ(cmd_packets[1], kCmd1);

  std::vector<std::vector<uint8_t>> snoop_packets = snoop_sent_command_packets();
  ASSERT_EQ(snoop_packets.size(), 2u);
  EXPECT_EQ(snoop_packets[0], kCmd0);
  EXPECT_EQ(snoop_packets[1], kCmd1);
}

TEST_F(BtTransportUsbHciTransportProtocolTest, ReceiveManyAclPackets) {
  const std::vector<uint8_t> kAclBuffer = {
      0x04, 0x05  // arbitrary payload
  };

  const int kNumPackets = 50;
  for (int i = 0; i < kNumPackets; i++) {
    EXPECT_TRUE(fake_usb()->SendOneBulkInResponse(kAclBuffer));
    RunLoopUntilIdle();
  }

  ASSERT_EQ(received_acl_packets().size(), static_cast<size_t>(kNumPackets));
  for (const std::vector<uint8_t>& packet : received_acl_packets()) {
    EXPECT_EQ(packet.size(), kAclBuffer.size());
    EXPECT_EQ(packet, kAclBuffer);
  }

  RunLoopUntilIdle();
  auto packets = snoop_received_acl_packets();
  ASSERT_EQ(packets.size(), static_cast<size_t>(kNumPackets));
  for (const std::vector<uint8_t>& packet : packets) {
    EXPECT_EQ(packet, kAclBuffer);
  }
}

TEST_F(BtTransportUsbHciTransportProtocolTest, SendManyAclPackets) {
  const uint8_t kNumPackets = 8;
  fidl::Arena arena;
  size_t replies = 0;
  for (uint8_t i = 0; i < kNumPackets; i++) {
    std::vector<uint8_t> packet;
    // Vary the length of the packets (start small)
    if (i % 2) {
      packet = std::vector<uint8_t>(1, i);
    } else {
      packet = std::vector<uint8_t>(10, i);
    }
    auto packet_view = fidl::VectorView<uint8_t>::FromExternal(packet);
    hci_transport_client_->Send(fhbt::wire::SentPacket::WithAcl(arena, packet_view))
        .Then([&](fidl::WireUnownedResult<fhbt::HciTransport::Send>& result) {
          EXPECT_TRUE(result.ok());
          replies++;
        });
  }
  RunUntil(
      [&] { return replies == kNumPackets && snoop_sent_acl_packets().size() == kNumPackets; });

  std::vector<std::vector<uint8_t>> packets = fake_usb()->received_acl_packets();
  ASSERT_EQ(packets.size(), kNumPackets);
  for (uint8_t i = 0; i < kNumPackets; i++) {
    if (i % 2) {
      EXPECT_EQ(packets[i], std::vector<uint8_t>(1, i));
    } else {
      EXPECT_EQ(packets[i], std::vector<uint8_t>(10, i));
    }
  }

  std::vector<std::vector<uint8_t>> snoop_packets = snoop_sent_acl_packets();
  ASSERT_EQ(snoop_packets.size(), kNumPackets);
  for (uint8_t i = 0; i < kNumPackets; i++) {
    std::vector<uint8_t> expectedSnoopPacket;
    if (i % 2) {
      expectedSnoopPacket = std::vector<uint8_t>(1, i);
    } else {
      expectedSnoopPacket = std::vector<uint8_t>(10, i);
    }
    EXPECT_EQ(snoop_packets[i], expectedSnoopPacket);
  }
}

TEST_F(BtTransportUsbHciTransportProtocolTest, OversizedAclPacketDroppedSafely) {
  ConfigureSco(fhbt::ScoCodingFormat::kCvsd, fhbt::ScoEncoding::kBits8, fhbt::ScoSampleRate::kKhz8);
  RunLoopUntilIdle();

  fidl::Arena arena;
  std::vector<uint8_t> oversized_acl(1029, 0xAB);
  bool oversized_acl_replied = false;
  hci_transport_client_
      ->Send(fhbt::wire::SentPacket::WithAcl(
          arena, fidl::VectorView<uint8_t>::FromExternal(oversized_acl)))
      .Then([&](fidl::WireUnownedResult<fhbt::HciTransport::Send>& result) {
        EXPECT_TRUE(result.ok());
        oversized_acl_replied = true;
      });
  RunLoopUntilIdle();
  EXPECT_TRUE(oversized_acl_replied);
  EXPECT_TRUE(fake_usb()->received_acl_packets().empty());

  // Confirm valid ACL packet and max-size SCO packet (258 bytes) still succeed afterwards.
  std::vector<uint8_t> valid_acl = {0x11, 0x22};
  bool valid_acl_replied = false;
  hci_transport_client_
      ->Send(fhbt::wire::SentPacket::WithAcl(arena,
                                             fidl::VectorView<uint8_t>::FromExternal(valid_acl)))
      .Then([&](fidl::WireUnownedResult<fhbt::HciTransport::Send>& result) {
        EXPECT_TRUE(result.ok());
        valid_acl_replied = true;
      });
  RunUntil([&] { return valid_acl_replied; });
  ASSERT_EQ(fake_usb()->received_acl_packets().size(), 1u);
  EXPECT_EQ(fake_usb()->received_acl_packets()[0], valid_acl);

  std::vector<uint8_t> max_sco(kScoMaxPacketSize, 0x5A);
  bool max_sco_replied = false;
  sco_client_.value()
      ->Send(fidl::VectorView<uint8_t>::FromExternal(max_sco))
      .Then([&](fidl::WireUnownedResult<fhbt::ScoConnection::Send>& result) {
        EXPECT_TRUE(result.ok());
        max_sco_replied = true;
      });
  RunUntil([&] { return max_sco_replied; });
  ASSERT_EQ(fake_usb()->received_sco_packets().size(), 1u);
  EXPECT_EQ(fake_usb()->received_sco_packets()[0], max_sco);
}

TEST_F(BtTransportUsbHciTransportProtocolTest, SendIsoPacketRepliesAndDropsSafely) {
  fidl::Arena arena;
  std::vector<uint8_t> iso_packet = {0xAA, 0xBB, 0xCC};
  bool iso_replied = false;
  hci_transport_client_
      ->Send(fhbt::wire::SentPacket::WithIso(arena,
                                             fidl::VectorView<uint8_t>::FromExternal(iso_packet)))
      .Then([&](fidl::WireUnownedResult<fhbt::HciTransport::Send>& result) {
        EXPECT_TRUE(result.ok());
        iso_replied = true;
      });
  RunLoopUntilIdle();
  EXPECT_TRUE(iso_replied);
  EXPECT_FALSE(NodeRemoved());

  // Subsequent valid ACL sends still succeed.
  std::vector<uint8_t> acl = {0x01, 0x02};
  bool acl_replied = false;
  hci_transport_client_
      ->Send(fhbt::wire::SentPacket::WithAcl(arena, fidl::VectorView<uint8_t>::FromExternal(acl)))
      .Then([&](fidl::WireUnownedResult<fhbt::HciTransport::Send>& result) {
        EXPECT_TRUE(result.ok());
        acl_replied = true;
      });
  RunUntil([&] { return acl_replied; });
  ASSERT_EQ(fake_usb()->received_acl_packets().size(), 1u);
  EXPECT_EQ(fake_usb()->received_acl_packets()[0], acl);
}

TEST_F(BtTransportUsbHciTransportProtocolTest, EmptyAclAndScoPacketsDroppedSafely) {
  ConfigureSco(fhbt::ScoCodingFormat::kCvsd, fhbt::ScoEncoding::kBits8, fhbt::ScoSampleRate::kKhz8);
  RunLoopUntilIdle();

  const size_t acl_queued_before =
      fake_usb()->endpoint(fake_usb()->bulk_out_addr()).total_queued_count();
  const size_t sco_queued_before =
      fake_usb()->endpoint(fake_usb()->isoc_out_addr()).total_queued_count();

  fidl::Arena arena;
  std::vector<uint8_t> empty_acl;
  bool empty_acl_replied = false;
  hci_transport_client_
      ->Send(fhbt::wire::SentPacket::WithAcl(arena,
                                             fidl::VectorView<uint8_t>::FromExternal(empty_acl)))
      .Then([&](fidl::WireUnownedResult<fhbt::HciTransport::Send>& result) {
        EXPECT_TRUE(result.ok());
        empty_acl_replied = true;
      });

  std::vector<uint8_t> empty_sco;
  bool empty_sco_replied = false;
  sco_client_.value()
      ->Send(fidl::VectorView<uint8_t>::FromExternal(empty_sco))
      .Then([&](fidl::WireUnownedResult<fhbt::ScoConnection::Send>& result) {
        EXPECT_TRUE(result.ok());
        empty_sco_replied = true;
      });
  RunLoopUntilIdle();

  EXPECT_TRUE(empty_acl_replied);
  EXPECT_TRUE(empty_sco_replied);
  EXPECT_EQ(fake_usb()->endpoint(fake_usb()->bulk_out_addr()).total_queued_count(),
            acl_queued_before);
  EXPECT_EQ(fake_usb()->endpoint(fake_usb()->isoc_out_addr()).total_queued_count(),
            sco_queued_before);
  EXPECT_TRUE(fake_usb()->received_acl_packets().empty());
  EXPECT_TRUE(fake_usb()->received_sco_packets().empty());
  EXPECT_FALSE(NodeRemoved());

  // Confirm valid ACL and SCO sends still succeed afterwards.
  std::vector<uint8_t> valid_acl = {0x12, 0x34};
  bool valid_acl_replied = false;
  hci_transport_client_
      ->Send(fhbt::wire::SentPacket::WithAcl(arena,
                                             fidl::VectorView<uint8_t>::FromExternal(valid_acl)))
      .Then([&](fidl::WireUnownedResult<fhbt::HciTransport::Send>& result) {
        EXPECT_TRUE(result.ok());
        valid_acl_replied = true;
      });

  std::vector<uint8_t> valid_sco = {0x56, 0x78};
  bool valid_sco_replied = false;
  sco_client_.value()
      ->Send(fidl::VectorView<uint8_t>::FromExternal(valid_sco))
      .Then([&](fidl::WireUnownedResult<fhbt::ScoConnection::Send>& result) {
        EXPECT_TRUE(result.ok());
        valid_sco_replied = true;
      });

  RunUntil([&] { return valid_acl_replied && valid_sco_replied; });
  ASSERT_EQ(fake_usb()->received_acl_packets().size(), 1u);
  EXPECT_EQ(fake_usb()->received_acl_packets()[0], valid_acl);
  ASSERT_EQ(fake_usb()->received_sco_packets().size(), 1u);
  EXPECT_EQ(fake_usb()->received_sco_packets()[0], valid_sco);
}

TEST_F(BtTransportUsbHciTransportProtocolTest, SendManyScoPackets) {
  ConfigureSco(fhbt::ScoCodingFormat::kCvsd, fhbt::ScoEncoding::kBits8, fhbt::ScoSampleRate::kKhz8);
  RunLoopUntilIdle();
  EXPECT_EQ(fake_usb()->isoc_interface_alt(), 1);
  const uint8_t kNumPackets = 8;
  size_t replies = 0;
  for (uint8_t i = 0; i < kNumPackets; i++) {
    std::vector<uint8_t> kScoPacket = {i};

    auto packet_view = fidl::VectorView<uint8_t>::FromExternal(kScoPacket);
    sco_client_.value()
        ->Send(packet_view)
        .Then([&](fidl::WireUnownedResult<fhbt::ScoConnection::Send>& result) {
          EXPECT_TRUE(result.ok());
          replies++;
        });
  }

  RunUntil(
      [&] { return replies == kNumPackets && snoop_sent_sco_packets().size() == kNumPackets; });

  std::vector<std::vector<uint8_t>> sco_packets = fake_usb()->received_sco_packets();
  ASSERT_EQ(sco_packets.size(), kNumPackets);
  for (uint8_t i = 0; i < kNumPackets; i++) {
    EXPECT_EQ(sco_packets[i], std::vector<uint8_t>{i});
  }

  std::vector<std::vector<uint8_t>> snoop_packets = snoop_sent_sco_packets();
  ASSERT_EQ(snoop_packets.size(), kNumPackets);
  for (uint8_t i = 0; i < kNumPackets; i++) {
    std::vector<uint8_t> expectedSnoopPacket = {i};
    EXPECT_EQ(snoop_packets[i], expectedSnoopPacket);
  }
}

TEST_F(BtTransportUsbHciTransportProtocolTest, TooManyScoPacketsQueuedInDriver) {
  ConfigureSco(fhbt::ScoCodingFormat::kCvsd, fhbt::ScoEncoding::kBits8, fhbt::ScoSampleRate::kKhz8);
  RunLoopUntilIdle();
  EXPECT_EQ(fake_usb()->isoc_interface_alt(), 1);

  fake_usb()->HangSco();

  const uint8_t kNumPackets = 9;
  size_t failed = 0;
  for (uint8_t i = 0; i < kNumPackets; i++) {
    std::vector<uint8_t> kScoPacket = {i};

    auto packet_view = fidl::VectorView<uint8_t>::FromExternal(kScoPacket);
    sco_client_.value()
        ->Send(packet_view)
        .Then([&](fidl::WireUnownedResult<fhbt::ScoConnection::Send>& result) {
          // The completers of all the packets will never be called since the driver won't
          // process the data in queue, and the completers will all be closed when the server end of
          // SCO connection is closed.
          EXPECT_FALSE(result.ok());
          failed++;
        });
  }

  RunUntil([&] { return failed == kNumPackets; });
  fake_usb()->endpoint(fake_usb()->isoc_out_addr()).WaitForPendingRequests(8);
}

TEST_F(BtTransportUsbHciTransportProtocolTest, ReceiveManyScoPackets) {
  ConfigureSco(fhbt::ScoCodingFormat::kCvsd, fhbt::ScoEncoding::kBits8, fhbt::ScoSampleRate::kKhz8);
  RunLoopUntilIdle();

  const std::vector<uint8_t> kScoBuffer = {
      0x01,  // arbitrary header fields
      0x02,
      0x03,  // payload length
      0x04,  // arbitrary payload
      0x05, 0x06,
  };
  // Split the packet into 2 chunks to test recombination.
  const std::vector<uint8_t> kScoBufferChunk0(kScoBuffer.begin(), kScoBuffer.begin() + 4);
  const std::vector<uint8_t> kScoBufferChunk1(kScoBuffer.begin() + 4, kScoBuffer.end());

  const int kNumPackets = 25;
  for (int i = 0; i < kNumPackets; i++) {
    EXPECT_TRUE(fake_usb()->SendOneIsocInResponse(kScoBufferChunk0));
    EXPECT_TRUE(fake_usb()->SendOneIsocInResponse(kScoBufferChunk1));
    RunLoopUntilIdle();
  }

  ASSERT_EQ(received_sco_packets().size(), static_cast<size_t>(kNumPackets));
  for (const std::vector<uint8_t>& packet : received_sco_packets()) {
    EXPECT_EQ(packet.size(), kScoBuffer.size());
    EXPECT_EQ(packet, kScoBuffer);
  }

  auto packets = snoop_received_sco_packets();
  ASSERT_EQ(packets.size(), static_cast<size_t>(kNumPackets));
  for (const std::vector<uint8_t>& packet : packets) {
    EXPECT_EQ(packet, kScoBuffer);
  }
}

TEST_F(BtTransportUsbHciTransportProtocolTest, TwoScoConnections) {
  ConfigureSco(fhbt::ScoCodingFormat::kCvsd, fhbt::ScoEncoding::kBits8, fhbt::ScoSampleRate::kKhz8);
  RunLoopUntilIdle();

  {
    std::vector<uint8_t> kScoPacket = {1};
    bool replied = false;
    auto packet_view = fidl::VectorView<uint8_t>::FromExternal(kScoPacket);
    sco_client_.value()
        ->Send(packet_view)
        .Then([&](fidl::WireUnownedResult<fhbt::ScoConnection::Send>& result) {
          EXPECT_TRUE(result.ok());
          replied = true;
        });

    RunUntil([&] { return replied; });

    std::vector<std::vector<uint8_t>> sco_packets = fake_usb()->received_sco_packets();
    ASSERT_EQ(sco_packets.size(), 1U);
    EXPECT_EQ(sco_packets[0], std::vector<uint8_t>{1});
  }

  StopScoConnection();
  RunLoopUntilIdle();

  // Establish a new ScoConnection with the driver.
  ConfigureSco(fhbt::ScoCodingFormat::kCvsd, fhbt::ScoEncoding::kBits8, fhbt::ScoSampleRate::kKhz8);
  RunLoopUntilIdle();

  // Send Another SCO packet and make sure it's received.
  {
    std::vector<uint8_t> kScoPacket = {2};
    bool replied = false;
    auto packet_view = fidl::VectorView<uint8_t>::FromExternal(kScoPacket);
    sco_client_.value()
        ->Send(packet_view)
        .Then([&](fidl::WireUnownedResult<fhbt::ScoConnection::Send>& result) {
          EXPECT_TRUE(result.ok());
          replied = true;
        });

    RunUntil([&] { return replied; });

    std::vector<std::vector<uint8_t>> sco_packets = fake_usb()->received_sco_packets();
    ASSERT_EQ(sco_packets.size(), 2U);
    EXPECT_EQ(sco_packets[1], std::vector<uint8_t>{2});
  }
}

TEST_F(BtTransportUsbHciTransportProtocolTest, ReconfigureScoStopsPreviousAltSettingFirst) {
  ConfigureSco(fhbt::ScoCodingFormat::kCvsd, fhbt::ScoEncoding::kBits8, fhbt::ScoSampleRate::kKhz8);
  RunLoopUntilIdle();
  EXPECT_EQ(fake_usb()->isoc_interface_alt(), 1);
  EXPECT_TRUE(fake_usb()->isoc_in_enabled());
  EXPECT_TRUE(fake_usb()->isoc_out_enabled());
  fake_usb()->endpoint(fake_usb()->isoc_in_addr()).WaitForPendingRequests(1);

  // Reconfiguring directly while keeping the existing ScoConnection open (omitting |connection|)
  // must cancel and disable the previous alt setting before switching to alt 4.
  fidl::Arena arena;
  auto builder = fhbt::wire::HciTransportConfigureScoRequest::Builder(arena);
  ASSERT_EQ(hci_transport_client_
                ->ConfigureSco(builder.coding_format(fhbt::ScoCodingFormat::kCvsd)
                                   .encoding(fhbt::ScoEncoding::kBits16)
                                   .sample_rate(fhbt::ScoSampleRate::kKhz16)
                                   .Build())
                .status(),
            ZX_OK);
  RunLoopUntilIdle();
  EXPECT_EQ(fake_usb()->isoc_interface_alt(), 4);
  EXPECT_TRUE(fake_usb()->isoc_in_enabled());
  EXPECT_TRUE(fake_usb()->isoc_out_enabled());
  EXPECT_EQ(fake_usb()->endpoint(fake_usb()->isoc_in_addr()).cancel_count(), 1);
  EXPECT_EQ(fake_usb()->endpoint(fake_usb()->isoc_out_addr()).cancel_count(), 1);

  // Verify outbound and inbound SCO I/O both work on alt 4 over the kept ScoConnection.
  std::vector<uint8_t> kTxSco = {0x01, 0x02, 0x02, 0xAA, 0xBB};
  bool tx_replied = false;
  sco_client_.value()
      ->Send(fidl::VectorView<uint8_t>::FromExternal(kTxSco))
      .Then([&](fidl::WireUnownedResult<fhbt::ScoConnection::Send>& result) {
        EXPECT_TRUE(result.ok());
        tx_replied = true;
      });
  RunUntil([&] { return tx_replied; });
  ASSERT_EQ(fake_usb()->received_sco_packets().size(), 1u);
  EXPECT_EQ(fake_usb()->received_sco_packets()[0], kTxSco);

  const std::vector<uint8_t> kRxSco = {0x01, 0x02, 0x02, 0xCC, 0xDD};
  ASSERT_TRUE(fake_usb()->SendOneIsocInResponse(kRxSco));
  RunLoopUntilIdle();
  ASSERT_EQ(received_sco_packets().size(), 1u);
  EXPECT_EQ(received_sco_packets()[0], kRxSco);
}

TEST_F(BtTransportUsbHciTransportProtocolTest, ScoCancelOnStopDoesNotRemoveDevice) {
  ConfigureSco(fhbt::ScoCodingFormat::kCvsd, fhbt::ScoEncoding::kBits8, fhbt::ScoSampleRate::kKhz8);
  RunLoopUntilIdle();
  fake_usb()->HangSco();

  std::vector<uint8_t> kPacket = {0x33};
  auto failed = std::make_shared<bool>(false);
  sco_client_.value()
      ->Send(fidl::VectorView<uint8_t>::FromExternal(kPacket))
      .ThenExactlyOnce([failed](fidl::WireUnownedResult<fhbt::ScoConnection::Send>& result) {
        *failed = !result.ok();
      });
  RunLoopUntilIdle();
  fake_usb()->endpoint(fake_usb()->isoc_out_addr()).WaitForPendingRequests(1);

  // Stop() cancels the hung SCO write with ZX_ERR_CANCELED; the driver must drain cleanly without
  // requesting device removal and still accept a subsequent SCO connection.
  StopScoConnection();
  RunLoopUntilIdle();
  EXPECT_TRUE(*failed);
  EXPECT_TRUE(snoop_sent_sco_packets().empty());
  EXPECT_FALSE(NodeRemoved());

  fake_usb()->UnhangSco();
  ConfigureSco(fhbt::ScoCodingFormat::kCvsd, fhbt::ScoEncoding::kBits8, fhbt::ScoSampleRate::kKhz8);
  RunLoopUntilIdle();

  std::vector<uint8_t> kPacket2 = {0x44};
  bool replied = false;
  sco_client_.value()
      ->Send(fidl::VectorView<uint8_t>::FromExternal(kPacket2))
      .Then([&](fidl::WireUnownedResult<fhbt::ScoConnection::Send>& result) {
        EXPECT_TRUE(result.ok());
        replied = true;
      });
  RunUntil([&] { return replied; });
  ASSERT_EQ(fake_usb()->received_sco_packets().size(), 1u);
  EXPECT_EQ(fake_usb()->received_sco_packets()[0], kPacket2);
  EXPECT_FALSE(NodeRemoved());
}

TEST_F(BtTransportUsbHciTransportProtocolTest,
       ScoStopIsocInCancelFailureWithPendingRequestsTriggersRemove) {
  ConfigureSco(fhbt::ScoCodingFormat::kCvsd, fhbt::ScoEncoding::kBits8, fhbt::ScoSampleRate::kKhz8);
  RunLoopUntilIdle();
  fake_usb()->endpoint(fake_usb()->isoc_in_addr()).WaitForPendingRequests(1);

  // Inject a controller CancelAll failure on isoc_in while reads are pending. StopSco() must
  // return without deadlocking, leave endpoints enabled while DMA may still be active, and
  // schedule device removal.
  fake_usb()->endpoint(fake_usb()->isoc_in_addr()).SetCancelStatus(ZX_ERR_IO);
  StopScoConnection();
  RunUntil([&] { return NodeRemoved(); });
  EXPECT_TRUE(fake_usb()->isoc_in_enabled());
  EXPECT_TRUE(fake_usb()->isoc_out_enabled());

  // Allow TearDown()'s StopDriver() to cancel and drain the pending SCO reads cleanly.
  fake_usb()->endpoint(fake_usb()->isoc_in_addr()).SetCancelStatus(ZX_OK);
}

TEST_F(BtTransportUsbHciTransportProtocolTest,
       ScoStopCancelFailureWithPendingRequestsTriggersRemove) {
  ConfigureSco(fhbt::ScoCodingFormat::kCvsd, fhbt::ScoEncoding::kBits8, fhbt::ScoSampleRate::kKhz8);
  RunLoopUntilIdle();
  fake_usb()->HangSco();

  std::vector<uint8_t> kPacket = {0x55};
  sco_client_.value()
      ->Send(fidl::VectorView<uint8_t>::FromExternal(kPacket))
      .ThenExactlyOnce([](fidl::WireUnownedResult<fhbt::ScoConnection::Send>& result) {
        EXPECT_FALSE(result.ok());
      });
  RunLoopUntilIdle();
  fake_usb()->endpoint(fake_usb()->isoc_out_addr()).WaitForPendingRequests(1);

  // Inject a controller CancelAll failure while SCO writes are still pending. StopSco() must
  // return without deadlocking, leave endpoints enabled while DMA may still be active, and
  // schedule device removal.
  fake_usb()->endpoint(fake_usb()->isoc_out_addr()).SetCancelStatus(ZX_ERR_IO);
  StopScoConnection();
  RunUntil([&] { return NodeRemoved(); });
  EXPECT_TRUE(fake_usb()->isoc_in_enabled());
  EXPECT_TRUE(fake_usb()->isoc_out_enabled());

  // Reconfiguring SCO after the failed stop must also abort cleanly without changing alt settings.
  ConfigureSco(fhbt::ScoCodingFormat::kCvsd, fhbt::ScoEncoding::kBits16,
               fhbt::ScoSampleRate::kKhz16);
  RunLoopUntilIdle();
  EXPECT_EQ(fake_usb()->isoc_interface_alt(), 1);

  // Allow TearDown()'s StopDriver() to cancel and drain the pending SCO requests cleanly.
  fake_usb()->endpoint(fake_usb()->isoc_out_addr()).SetCancelStatus(ZX_OK);
}

TEST_F(BtTransportUsbHciTransportProtocolTest,
       BatchAclWriteErrorDoesNotReplySubsequentWriteCompleter) {
  fake_usb()->HangAcl();

  fidl::Arena arena;
  std::vector<uint8_t> kPkt0 = {0x01, 0x02};
  std::vector<uint8_t> kPkt1 = {0x03, 0x04};
  auto pkt0_ok = std::make_shared<bool>(false);
  auto pkt1_ok = std::make_shared<bool>(false);
  hci_transport_client_
      ->Send(fhbt::wire::SentPacket::WithAcl(arena, fidl::VectorView<uint8_t>::FromExternal(kPkt0)))
      .ThenExactlyOnce([pkt0_ok](fidl::WireUnownedResult<fhbt::HciTransport::Send>& result) {
        *pkt0_ok = result.ok();
      });
  hci_transport_client_
      ->Send(fhbt::wire::SentPacket::WithAcl(arena, fidl::VectorView<uint8_t>::FromExternal(kPkt1)))
      .ThenExactlyOnce([pkt1_ok](fidl::WireUnownedResult<fhbt::HciTransport::Send>& result) {
        *pkt1_ok = result.ok();
      });
  RunLoopUntilIdle();

  std::optional<frequest::Request> req0 =
      fake_usb()->endpoint(fake_usb()->bulk_out_addr()).TakeOnePendingRequest();
  std::optional<frequest::Request> req1 =
      fake_usb()->endpoint(fake_usb()->bulk_out_addr()).TakeOnePendingRequest();
  ASSERT_TRUE(req0.has_value());
  ASSERT_TRUE(req1.has_value());

  // Deliver [ZX_ERR_IO, ZX_OK] in a single batch; the second completion must not pop and reply
  // success to the first write's completer.
  std::vector<fendpoint::Completion> batch;
  fendpoint::Completion c0;
  c0.request(std::move(*req0)).status(ZX_ERR_IO).transfer_size(0);
  fendpoint::Completion c1;
  c1.request(std::move(*req1)).status(ZX_OK).transfer_size(kPkt1.size());
  batch.push_back(std::move(c0));
  batch.push_back(std::move(c1));
  ASSERT_TRUE(
      fake_usb()->endpoint(fake_usb()->bulk_out_addr()).SendBatchCompletions(std::move(batch)));

  RunUntil([&] { return NodeRemoved(); });
  // Drain any pending FIDL replies on the open client, then drain asynchronous WireClient teardown.
  RunLoopUntilIdle();
  hci_transport_client_ = {};
  RunLoopUntilIdle();
  EXPECT_FALSE(*pkt0_ok);
  EXPECT_FALSE(*pkt1_ok);
  EXPECT_TRUE(snoop_sent_acl_packets().empty());
}

TEST_F(BtTransportUsbHciTransportProtocolTest,
       CrossEventAclWriteErrorDoesNotReplySubsequentWriteCompleter) {
  fake_usb()->HangAcl();

  fidl::Arena arena;
  std::vector<uint8_t> kPkt0 = {0x01, 0x02};
  std::vector<uint8_t> kPkt1 = {0x03, 0x04};
  auto pkt0_ok = std::make_shared<bool>(false);
  auto pkt1_ok = std::make_shared<bool>(false);
  hci_transport_client_
      ->Send(fhbt::wire::SentPacket::WithAcl(arena, fidl::VectorView<uint8_t>::FromExternal(kPkt0)))
      .ThenExactlyOnce([pkt0_ok](fidl::WireUnownedResult<fhbt::HciTransport::Send>& result) {
        *pkt0_ok = result.ok();
      });
  hci_transport_client_
      ->Send(fhbt::wire::SentPacket::WithAcl(arena, fidl::VectorView<uint8_t>::FromExternal(kPkt1)))
      .ThenExactlyOnce([pkt1_ok](fidl::WireUnownedResult<fhbt::HciTransport::Send>& result) {
        *pkt1_ok = result.ok();
      });
  RunLoopUntilIdle();

  std::optional<frequest::Request> req0 =
      fake_usb()->endpoint(fake_usb()->bulk_out_addr()).TakeOnePendingRequest();
  std::optional<frequest::Request> req1 =
      fake_usb()->endpoint(fake_usb()->bulk_out_addr()).TakeOnePendingRequest();
  ASSERT_TRUE(req0.has_value());
  ASSERT_TRUE(req1.has_value());

  // Deliver ZX_ERR_IO and ZX_OK in two separate OnCompletion events before Stop() runs.
  // The latched USB error must prevent event #2 from popping and replying success to write #1.
  fendpoint::Completion c0;
  c0.request(std::move(*req0)).status(ZX_ERR_IO).transfer_size(0);
  ASSERT_TRUE(fake_usb()->endpoint(fake_usb()->bulk_out_addr()).SendRawCompletion(std::move(c0)));
  RunUntil([&] { return NodeRemoved(); });

  fendpoint::Completion c1;
  c1.request(std::move(*req1)).status(ZX_OK).transfer_size(kPkt1.size());
  ASSERT_TRUE(fake_usb()->endpoint(fake_usb()->bulk_out_addr()).SendRawCompletion(std::move(c1)));

  // Subsequent sends after a latched USB error must be rejected rather than queued.
  const size_t queued_before =
      fake_usb()->endpoint(fake_usb()->bulk_out_addr()).total_queued_count();
  std::vector<uint8_t> kPkt2 = {0x05, 0x06};
  auto pkt2_done = std::make_shared<bool>(false);
  auto pkt2_ok = std::make_shared<bool>(true);
  hci_transport_client_
      ->Send(fhbt::wire::SentPacket::WithAcl(arena, fidl::VectorView<uint8_t>::FromExternal(kPkt2)))
      .ThenExactlyOnce(
          [pkt2_ok, pkt2_done](fidl::WireUnownedResult<fhbt::HciTransport::Send>& result) {
            *pkt2_ok = result.ok();
            *pkt2_done = true;
          });
  RunUntil([&] { return *pkt2_done; });
  EXPECT_FALSE(*pkt2_ok);
  EXPECT_EQ(fake_usb()->endpoint(fake_usb()->bulk_out_addr()).total_queued_count(), queued_before);

  ASSERT_EQ(StopDriver().status_value(), ZX_OK);
  hci_transport_client_ = {};
  RunLoopUntilIdle();
  EXPECT_FALSE(*pkt0_ok);
  EXPECT_FALSE(*pkt1_ok);
  EXPECT_TRUE(snoop_sent_acl_packets().empty());
}

TEST_F(BtTransportUsbHciTransportProtocolTest,
       BatchScoWriteErrorDoesNotReplySubsequentWriteCompleter) {
  ConfigureSco(fhbt::ScoCodingFormat::kCvsd, fhbt::ScoEncoding::kBits8, fhbt::ScoSampleRate::kKhz8);
  RunLoopUntilIdle();
  fake_usb()->HangSco();

  std::vector<uint8_t> kPkt0 = {0x11};
  std::vector<uint8_t> kPkt1 = {0x22};
  auto pkt0_ok = std::make_shared<bool>(false);
  auto pkt1_ok = std::make_shared<bool>(false);
  sco_client_.value()
      ->Send(fidl::VectorView<uint8_t>::FromExternal(kPkt0))
      .ThenExactlyOnce([pkt0_ok](fidl::WireUnownedResult<fhbt::ScoConnection::Send>& result) {
        *pkt0_ok = result.ok();
      });
  sco_client_.value()
      ->Send(fidl::VectorView<uint8_t>::FromExternal(kPkt1))
      .ThenExactlyOnce([pkt1_ok](fidl::WireUnownedResult<fhbt::ScoConnection::Send>& result) {
        *pkt1_ok = result.ok();
      });
  RunLoopUntilIdle();

  std::optional<frequest::Request> req0 =
      fake_usb()->endpoint(fake_usb()->isoc_out_addr()).TakeOnePendingRequest();
  std::optional<frequest::Request> req1 =
      fake_usb()->endpoint(fake_usb()->isoc_out_addr()).TakeOnePendingRequest();
  ASSERT_TRUE(req0.has_value());
  ASSERT_TRUE(req1.has_value());

  std::vector<fendpoint::Completion> batch;
  fendpoint::Completion c0;
  c0.request(std::move(*req0)).status(ZX_ERR_IO).transfer_size(0);
  fendpoint::Completion c1;
  c1.request(std::move(*req1)).status(ZX_OK).transfer_size(kPkt1.size());
  batch.push_back(std::move(c0));
  batch.push_back(std::move(c1));
  ASSERT_TRUE(
      fake_usb()->endpoint(fake_usb()->isoc_out_addr()).SendBatchCompletions(std::move(batch)));

  RunUntil([&] { return NodeRemoved(); });
  RunLoopUntilIdle();
  sco_client_.reset();
  RunLoopUntilIdle();
  EXPECT_FALSE(*pkt0_ok);
  EXPECT_FALSE(*pkt1_ok);
  EXPECT_TRUE(snoop_sent_sco_packets().empty());
}

TEST_F(BtTransportUsbHciTransportProtocolTest,
       CrossEventScoWriteErrorDoesNotReplySubsequentWriteCompleter) {
  ConfigureSco(fhbt::ScoCodingFormat::kCvsd, fhbt::ScoEncoding::kBits8, fhbt::ScoSampleRate::kKhz8);
  RunLoopUntilIdle();
  fake_usb()->HangSco();

  std::vector<uint8_t> kPkt0 = {0x11};
  std::vector<uint8_t> kPkt1 = {0x22};
  auto pkt0_ok = std::make_shared<bool>(false);
  auto pkt1_ok = std::make_shared<bool>(false);
  sco_client_.value()
      ->Send(fidl::VectorView<uint8_t>::FromExternal(kPkt0))
      .ThenExactlyOnce([pkt0_ok](fidl::WireUnownedResult<fhbt::ScoConnection::Send>& result) {
        *pkt0_ok = result.ok();
      });
  sco_client_.value()
      ->Send(fidl::VectorView<uint8_t>::FromExternal(kPkt1))
      .ThenExactlyOnce([pkt1_ok](fidl::WireUnownedResult<fhbt::ScoConnection::Send>& result) {
        *pkt1_ok = result.ok();
      });
  RunLoopUntilIdle();

  std::optional<frequest::Request> req0 =
      fake_usb()->endpoint(fake_usb()->isoc_out_addr()).TakeOnePendingRequest();
  std::optional<frequest::Request> req1 =
      fake_usb()->endpoint(fake_usb()->isoc_out_addr()).TakeOnePendingRequest();
  ASSERT_TRUE(req0.has_value());
  ASSERT_TRUE(req1.has_value());

  fendpoint::Completion c0;
  c0.request(std::move(*req0)).status(ZX_ERR_IO).transfer_size(0);
  ASSERT_TRUE(fake_usb()->endpoint(fake_usb()->isoc_out_addr()).SendRawCompletion(std::move(c0)));
  RunUntil([&] { return NodeRemoved(); });

  fendpoint::Completion c1;
  c1.request(std::move(*req1)).status(ZX_OK).transfer_size(kPkt1.size());
  ASSERT_TRUE(fake_usb()->endpoint(fake_usb()->isoc_out_addr()).SendRawCompletion(std::move(c1)));

  // StopSco() after a latched error must still drain pending SCO requests without deadlocking.
  StopScoConnection();
  RunLoopUntilIdle();
  EXPECT_FALSE(*pkt0_ok);
  EXPECT_FALSE(*pkt1_ok);
  EXPECT_TRUE(snoop_sent_sco_packets().empty());
}

TEST_F(BtTransportUsbHciTransportProtocolTest,
       CrossEventBulkInErrorDoesNotRequeueSubsequentCompletion) {
  FakeBtEndpoint& ep = fake_usb()->endpoint(fake_usb()->bulk_in_addr());
  ep.WaitForPendingRequests(2);
  const size_t queued_before = ep.total_queued_count();

  std::optional<frequest::Request> req0 = ep.TakeOnePendingRequest();
  std::optional<frequest::Request> req1 = ep.TakeOnePendingRequest();
  ASSERT_TRUE(req0.has_value());
  ASSERT_TRUE(req1.has_value());

  fendpoint::Completion c0;
  c0.request(std::move(*req0)).status(ZX_ERR_IO).transfer_size(0);
  ASSERT_TRUE(ep.SendRawCompletion(std::move(c0)));
  RunUntil([&] { return NodeRemoved(); });

  // Delivering a second completion before Stop() must not re-queue requests or emit data.
  fendpoint::Completion c1;
  c1.request(std::move(*req1)).status(ZX_OK).transfer_size(0);
  ASSERT_TRUE(ep.SendRawCompletion(std::move(c1)));

  ASSERT_EQ(StopDriver().status_value(), ZX_OK);
  EXPECT_EQ(ep.total_queued_count(), queued_before);
  EXPECT_TRUE(received_acl_packets().empty());
}

TEST_F(BtTransportUsbHciTransportProtocolTest,
       OutCompletionExceedingRegionSizeRejectedWithoutSnoopLeak) {
  fake_usb()->HangAcl();

  fidl::Arena arena;
  std::vector<uint8_t> kPkt = {0x11, 0x22};
  auto send_ok = std::make_shared<bool>(false);
  hci_transport_client_
      ->Send(fhbt::wire::SentPacket::WithAcl(arena, fidl::VectorView<uint8_t>::FromExternal(kPkt)))
      .ThenExactlyOnce([send_ok](fidl::WireUnownedResult<fhbt::HciTransport::Send>& result) {
        *send_ok = result.ok();
      });
  RunLoopUntilIdle();

  std::optional<frequest::Request> req =
      fake_usb()->endpoint(fake_usb()->bulk_out_addr()).TakeOnePendingRequest();
  ASSERT_TRUE(req.has_value());

  // Report transfer_size (64) larger than BufferRegion.size (2) while still within
  // ACL_MAX_FRAME_SIZE and the page-rounded VMO size. The driver must reject it without leaking
  // stale VMO bytes to snoop or replying success.
  fendpoint::Completion oversized;
  oversized.request(std::move(*req)).status(ZX_OK).transfer_size(64);
  ASSERT_TRUE(
      fake_usb()->endpoint(fake_usb()->bulk_out_addr()).SendRawCompletion(std::move(oversized)));

  RunUntil([&] { return NodeRemoved(); });
  RunLoopUntilIdle();
  hci_transport_client_ = {};
  RunLoopUntilIdle();
  EXPECT_FALSE(*send_ok);
  EXPECT_TRUE(snoop_sent_acl_packets().empty());
}

// Verifies that USB completions invoked on the EndpointClient completion thread safely marshal all
// FIDL binding, snoop, and completer operations onto the driver dispatcher.
TEST_F(BtTransportUsbHciTransportProtocolTest, UsbCompletionsOnBackgroundThreads) {
  ConfigureSco(fhbt::ScoCodingFormat::kCvsd, fhbt::ScoEncoding::kBits8, fhbt::ScoSampleRate::kKhz8);
  RunLoopUntilIdle();

  fake_usb()->HangAcl();
  fake_usb()->HangSco();

  fidl::Arena arena;
  std::vector<uint8_t> kAclOut = {0x10, 0x20, 0x30};
  bool acl_write_replied = false;
  hci_transport_client_
      ->Send(
          fhbt::wire::SentPacket::WithAcl(arena, fidl::VectorView<uint8_t>::FromExternal(kAclOut)))
      .Then([&](fidl::WireUnownedResult<fhbt::HciTransport::Send>& result) {
        EXPECT_TRUE(result.ok());
        acl_write_replied = true;
      });

  std::vector<uint8_t> kScoOut = {0x40, 0x50};
  bool sco_write_replied = false;
  ASSERT_TRUE(sco_client_.has_value());
  sco_client_.value()
      ->Send(fidl::VectorView<uint8_t>::FromExternal(kScoOut))
      .Then([&](fidl::WireUnownedResult<fhbt::ScoConnection::Send>& result) {
        EXPECT_TRUE(result.ok());
        sco_write_replied = true;
      });
  RunLoopUntilIdle();
  fake_usb()->endpoint(fake_usb()->bulk_out_addr()).WaitForPendingRequests(1);
  fake_usb()->endpoint(fake_usb()->isoc_out_addr()).WaitForPendingRequests(1);
  EXPECT_FALSE(acl_write_replied);
  EXPECT_FALSE(sco_write_replied);

  // Trigger every USB completion path from a background thread: single-chunk and multi-chunk HCI
  // events, inbound/outbound ACL, and multi-chunk inbound + outbound SCO.
  const std::vector<uint8_t> kEventPacket = {0x01, 0x02, 0xAA, 0xBB};
  const std::vector<uint8_t> kEventPart1(kEventPacket.begin(), kEventPacket.begin() + 3);
  const std::vector<uint8_t> kEventPart2(kEventPacket.begin() + 3, kEventPacket.end());
  const std::vector<uint8_t> kAclIn = {0x04, 0x05, 0x06};
  const std::vector<uint8_t> kScoIn = {0x01, 0x02, 0x03, 0x04, 0x05, 0x06};
  const std::vector<uint8_t> kScoInPart1(kScoIn.begin(), kScoIn.begin() + 4);
  const std::vector<uint8_t> kScoInPart2(kScoIn.begin() + 4, kScoIn.end());

  std::thread usb_thread([&] {
    EXPECT_TRUE(fake_usb()->SendHciEvent(kEventPacket));
    EXPECT_TRUE(fake_usb()->SendHciEvent(kEventPart1));
    EXPECT_TRUE(fake_usb()->SendHciEvent(kEventPart2));
    EXPECT_TRUE(fake_usb()->SendOneBulkInResponse(kAclIn));
    EXPECT_TRUE(fake_usb()->CompleteOneBulkOutRequest());
    EXPECT_TRUE(fake_usb()->SendOneIsocInResponse(kScoInPart1));
    EXPECT_TRUE(fake_usb()->SendOneIsocInResponse(kScoInPart2));
    EXPECT_TRUE(fake_usb()->CompleteOneIsocOutRequest());
  });
  usb_thread.join();

  // Run posted tasks on the driver dispatcher and verify all FIDL replies, received packets, and
  // snoop observations were delivered.
  RunUntil([&] {
    return acl_write_replied && sco_write_replied && received_event_packets().size() == 2u &&
           received_acl_packets().size() == 1u && received_sco_packets().size() == 1u &&
           snoop_sent_acl_packets().size() == 1u && snoop_sent_sco_packets().size() == 1u;
  });

  EXPECT_EQ(received_event_packets()[0], kEventPacket);
  EXPECT_EQ(received_event_packets()[1], kEventPacket);
  ASSERT_EQ(snoop_received_event_packets().size(), 2u);

  EXPECT_EQ(received_acl_packets()[0], kAclIn);
  ASSERT_EQ(snoop_received_acl_packets().size(), 1u);
  EXPECT_EQ(snoop_sent_acl_packets()[0], kAclOut);

  EXPECT_EQ(received_sco_packets()[0], kScoIn);
  ASSERT_EQ(snoop_received_sco_packets().size(), 1u);
  EXPECT_EQ(snoop_sent_sco_packets()[0], kScoOut);
}

// Stress-tests concurrent USB completions on a background thread while the dispatcher thread
// actively processes FIDL events, acknowledges snoop packets, and reconnects the snoop client.
TEST_F(BtTransportUsbHciTransportProtocolTest, ConcurrentUsbCompletionsAndSnoopReconnection) {
  const std::vector<uint8_t> kEvent = {0x01, 0x01, 0x02};
  const std::vector<uint8_t> kAcl = {0x04, 0x05};
  constexpr int kIterations = 40;
  sync_completion_t reconnected;
  std::atomic_bool done = false;

  // Stream HCI event and ACL completions from a background USB thread, pausing midway until at
  // least one snoop reconnect completes so traffic overlaps both before and after reconnection.
  std::thread usb_thread([&] {
    for (int i = 0; i < kIterations; i++) {
      if (i == kIterations / 2) {
        sync_completion_wait(&reconnected, ZX_TIME_INFINITE);
      }
      EXPECT_TRUE(fake_usb()->SendHciEvent(kEvent));
      EXPECT_TRUE(fake_usb()->SendOneBulkInResponse(kAcl));
    }
    done.store(true);
  });

  // Drive the dispatcher loop concurrently and tear down/rebind the snoop client up to 3 times
  // once packets start arriving.
  size_t reconnects = 0;
  while (!done.load()) {
    RunLoopUntilIdle();
    if (reconnects < 3 && !snoop_received_event_packets().empty()) {
      snoop_client() = {};
      RunLoopUntilIdle();
      zx::result<fidl::ClientEnd<fhbt::Snoop>> snoop_client_end =
          driver_test().Connect<fhbt::HciService::Snoop>();
      ASSERT_TRUE(snoop_client_end.is_ok());
      snoop_client().Bind(std::move(*snoop_client_end), dispatcher(), this);
      RunLoopUntilIdle();
      reconnects++;
      sync_completion_signal(&reconnected);
    }
    std::this_thread::yield();
  }

  // Drain any remaining posted completion tasks and confirm every event and ACL packet arrived.
  usb_thread.join();
  RunLoopUntilIdle();

  ASSERT_GT(reconnects, 0u);
  EXPECT_EQ(received_event_packets().size(), static_cast<size_t>(kIterations));
  EXPECT_EQ(received_acl_packets().size(), static_cast<size_t>(kIterations));
}

// Verifies that exhausting ACL write requests closes HciTransport cleanly without racing
// background ACL write completions, and that a subsequent HciTransport client can send ACL packets.
TEST_F(BtTransportUsbHciTransportProtocolTest,
       AclWriteExhaustionClosesHciTransportSafelyWithBackgroundCompletions) {
  // Hang outbound ACL USB requests and fill all 10 free ACL write request slots.
  fake_usb()->HangAcl();

  fidl::Arena arena;
  constexpr size_t kAclWriteReqCount = 10;
  size_t failed_sends = 0;
  for (size_t i = 0; i < kAclWriteReqCount; i++) {
    std::vector<uint8_t> packet = {static_cast<uint8_t>(i)};
    hci_transport_client_
        ->Send(
            fhbt::wire::SentPacket::WithAcl(arena, fidl::VectorView<uint8_t>::FromExternal(packet)))
        .Then([&](fidl::WireUnownedResult<fhbt::HciTransport::Send>& result) {
          if (!result.ok()) {
            failed_sends++;
          }
        });
  }
  RunLoopUntilIdle();
  fake_usb()->endpoint(fake_usb()->bulk_out_addr()).WaitForPendingRequests(kAclWriteReqCount);

  // Send an 11th ACL packet with the pool exhausted; the driver should reply and close the
  // HciTransport binding.
  bool eleventh_replied = false;
  {
    std::vector<uint8_t> overflow_packet = {0xFF};
    hci_transport_client_
        ->Send(fhbt::wire::SentPacket::WithAcl(
            arena, fidl::VectorView<uint8_t>::FromExternal(overflow_packet)))
        .Then([&](fidl::WireUnownedResult<fhbt::HciTransport::Send>& result) {
          eleventh_replied = result.ok();
        });
  }
  RunLoopUntilIdle();
  EXPECT_TRUE(eleventh_replied);

  // Complete all 10 in-flight ACL writes on a background thread after the binding closed. Each
  // completion should recycle its USB request, pop its closed completer, and still log to snoop.
  std::thread usb_thread([&] {
    for (size_t i = 0; i < kAclWriteReqCount; i++) {
      EXPECT_TRUE(fake_usb()->CompleteOneBulkOutRequest());
    }
  });
  usb_thread.join();
  RunUntil([&] {
    return failed_sends == kAclWriteReqCount &&
           snoop_sent_acl_packets().size() == kAclWriteReqCount;
  });

  // Reconnect a new HciTransport client and confirm it can send ACL packets cleanly using the
  // recycled write requests and drained completer queue.
  fake_usb()->UnhangAcl();
  hci_transport_client_ = {};
  RunLoopUntilIdle();
  zx::result<fidl::ClientEnd<fhbt::HciTransport>> hci_client_end =
      driver_test().Connect<fhbt::HciService::HciTransport>();
  ASSERT_TRUE(hci_client_end.is_ok());
  hci_transport_client_.Bind(std::move(*hci_client_end), dispatcher(), this);

  bool new_send_ok = false;
  std::vector<uint8_t> new_packet = {0x42, 0x43};
  hci_transport_client_
      ->Send(fhbt::wire::SentPacket::WithAcl(arena,
                                             fidl::VectorView<uint8_t>::FromExternal(new_packet)))
      .Then([&](fidl::WireUnownedResult<fhbt::HciTransport::Send>& result) {
        new_send_ok = result.ok();
      });
  RunUntil([&] { return new_send_ok && snoop_sent_acl_packets().size() == kAclWriteReqCount + 1; });
}

// Verifies that closing a ScoConnection while a SCO write is in flight still pops the closed
// connection's callback after sco_connection_server_ resets, rather than stranding it for a
// subsequent ScoConnection.
TEST_F(BtTransportUsbHciTransportProtocolTest, ScoCloseWithInFlightWriteDrainsCallbackQueue) {
  // Configure SCO connection #1, hold outbound SCO writes, and pop the in-flight USB request out
  // of FakeUsbDevice so CancelAll() in OnScoStop() does not cancel it prematurely.
  ConfigureSco(fhbt::ScoCodingFormat::kCvsd, fhbt::ScoEncoding::kBits8, fhbt::ScoSampleRate::kKhz8);
  RunLoopUntilIdle();
  fake_usb()->HangSco();

  std::vector<uint8_t> kPacket1 = {0x11};
  auto conn1_ok = std::make_shared<bool>(true);
  ASSERT_TRUE(sco_client_.has_value());
  sco_client_.value()
      ->Send(fidl::VectorView<uint8_t>::FromExternal(kPacket1))
      .ThenExactlyOnce([conn1_ok](fidl::WireUnownedResult<fhbt::ScoConnection::Send>& result) {
        *conn1_ok = result.ok();
      });
  RunLoopUntilIdle();
  std::optional<frequest::Request> in_flight_req = fake_usb()->TakeOneIsocOutRequest();
  ASSERT_TRUE(in_flight_req.has_value());

  // Stop connection #1 while its USB write is in flight: Stop() schedules
  // sco_connection_server_.reset() ahead of the write completion and waits for the write to finish.
  ASSERT_TRUE(sco_client_.has_value());
  ASSERT_TRUE(sco_client_.value()->Stop().ok());
  [[maybe_unused]] auto unused_client_end = sco_client_.value().UnbindMaybeGetEndpoint();
  sco_client_.reset();

  // Wait for OnScoStop() to call CancelAll() on the ISOC out endpoint, then complete the held
  // write from a background thread so OnScoStop() unblocks and the posted completion drains
  // connection #1's stale callback.
  std::thread usb_thread1([&] {
    fake_usb()->endpoint(fake_usb()->isoc_out_addr()).WaitForCancelCount(1);
    fake_usb()->CompleteIsocOutRequest(std::move(*in_flight_req));
  });
  RunLoopUntilIdle();
  usb_thread1.join();
  RunUntil([&] { return !*conn1_ok && snoop_sent_sco_packets().size() == 1u; });

  // Attach connection #2 and queue a new hung SCO write.
  ConfigureSco(fhbt::ScoCodingFormat::kCvsd, fhbt::ScoEncoding::kBits8, fhbt::ScoSampleRate::kKhz8);
  RunLoopUntilIdle();
  ASSERT_TRUE(sco_client_.has_value());

  bool conn2_replied = false;
  std::vector<uint8_t> kPacket2 = {0x22};
  sco_client_.value()
      ->Send(fidl::VectorView<uint8_t>::FromExternal(kPacket2))
      .Then([&](fidl::WireUnownedResult<fhbt::ScoConnection::Send>& result) {
        EXPECT_TRUE(result.ok());
        conn2_replied = true;
      });
  RunLoopUntilIdle();
  fake_usb()->endpoint(fake_usb()->isoc_out_addr()).WaitForPendingRequests(1);
  EXPECT_FALSE(conn2_replied);

  // Complete connection #2's write on a background thread and verify its Send() replies directly
  // (confirming connection #1's callback was not left stranded at the head of the queue).
  std::thread usb_thread2([&] { EXPECT_TRUE(fake_usb()->CompleteOneIsocOutRequest()); });
  usb_thread2.join();
  RunUntil([&] { return conn2_replied && snoop_sent_sco_packets().size() == 2u; });
}

TEST_F(BtTransportUsbHciTransportProtocolTest, ScoEndpointUnbindUnblocksOnScoStop) {
  ConfigureSco(fhbt::ScoCodingFormat::kCvsd, fhbt::ScoEncoding::kBits8, fhbt::ScoSampleRate::kKhz8);
  RunLoopUntilIdle();
  fake_usb()->HangSco();

  std::vector<uint8_t> kPacket = {0x77};
  sco_client_.value()
      ->Send(fidl::VectorView<uint8_t>::FromExternal(kPacket))
      .Then([](fidl::WireUnownedResult<fhbt::ScoConnection::Send>& result) {
        EXPECT_FALSE(result.ok());
      });
  RunLoopUntilIdle();
  std::optional<frequest::Request> held_req = fake_usb()->TakeOneIsocOutRequest();
  ASSERT_TRUE(held_req.has_value());

  ASSERT_TRUE(sco_client_.value()->Stop().ok());
  [[maybe_unused]] auto unused_client_end = sco_client_.value().UnbindMaybeGetEndpoint();
  sco_client_.reset();

  // After OnScoStop() calls CancelAll() and enters its write-drain wait, close the ISOC OUT
  // endpoint channel to simulate controller disconnect; OnEndpointUnbind must wake OnScoStop().
  std::thread unbind_thread([&] {
    fake_usb()->endpoint(fake_usb()->isoc_out_addr()).WaitForCancelCount(1);
    fake_usb()->endpoint(fake_usb()->isoc_out_addr()).CloseChannel(ZX_ERR_PEER_CLOSED);
  });
  RunLoopUntilIdle();
  unbind_thread.join();

  EXPECT_FALSE(fake_usb()->isoc_in_enabled());
  EXPECT_FALSE(fake_usb()->isoc_out_enabled());
  RunUntil([&] { return NodeRemoved(); });
}

TEST_F(BtTransportUsbHciTransportProtocolTest, UnexpectedEndpointUnbindTriggersAsyncRemove) {
  fake_usb()->endpoint(fake_usb()->bulk_in_addr()).WaitForPendingRequests(1);
  fake_usb()->endpoint(fake_usb()->bulk_in_addr()).CloseChannel(ZX_ERR_PEER_CLOSED);
  RunUntil([&] { return NodeRemoved(); });
}

TEST_F(BtTransportUsbHciTransportProtocolTest, MalformedCompletionsHandledSafely) {
  // 1. Zero-length ZX_OK HCI event and ACL completions should be handled without crashing or
  // removing the device.
  EXPECT_TRUE(fake_usb()->SendHciEvent({}));
  EXPECT_TRUE(fake_usb()->SendOneBulkInResponse({}));
  RunLoopUntilIdle();
  EXPECT_FALSE(NodeRemoved());

  // 2. Completion with transfer_size exceeding ACL_MAX_FRAME_SIZE triggers error removal without
  // out-of-bounds reads.
  std::optional<frequest::Request> bulk_in_req =
      fake_usb()->endpoint(fake_usb()->bulk_in_addr()).TakeOnePendingRequest();
  ASSERT_TRUE(bulk_in_req.has_value());
  fendpoint::Completion oversized_completion;
  oversized_completion.request(std::move(*bulk_in_req)).status(ZX_OK).transfer_size(4096);
  ASSERT_TRUE(fake_usb()
                  ->endpoint(fake_usb()->bulk_in_addr())
                  .SendRawCompletion(std::move(oversized_completion)));
  RunUntil([&] { return NodeRemoved(); });
}

TEST_F(BtTransportUsbHciTransportProtocolTest, MissingRequestInCompletionHandledSafely) {
  fendpoint::Completion missing_req_completion;
  missing_req_completion.status(ZX_OK).transfer_size(4);
  ASSERT_TRUE(fake_usb()
                  ->endpoint(fake_usb()->interrupt_addr())
                  .SendRawCompletion(std::move(missing_req_completion)));
  RunUntil([&] { return NodeRemoved(); });
}

// Verifies that a USB response error on the EndpointClient completion thread marshals device
// removal onto the driver dispatcher rather than calling it directly on the USB completion thread.
TEST_F(BtTransportUsbHciTransportProtocolTest,
       UsbResponseErrorFromBackgroundThreadMarshalsRemoveToDispatcher) {
  // Fail a bulk-in USB request on a background thread and confirm the node is not removed
  // synchronously on the USB completion thread.
  std::thread usb_thread([&] { EXPECT_TRUE(fake_usb()->FailOneBulkInRequest(ZX_ERR_IO)); });
  usb_thread.join();
  EXPECT_FALSE(NodeRemoved());

  // Run the driver dispatcher and confirm the posted removal task drops the node.
  RunUntil([&] { return NodeRemoved(); });
}

// Verifies that USB completion and error tasks queued behind Stop() are ignored safely without
// touching the stopped Device object.
TEST_F(BtTransportUsbHciTransportProtocolTest,
       UnbindAndReleaseDropPendingPostedUsbCompletionTasks) {
  // Post a task ahead of StopDriver()'s PrepareStop task so that when StopDriver() pumps the
  // dispatcher, this task triggers USB completions from a background thread *after* PrepareStop
  // has been enqueued — placing the PostToDispatcher() tasks behind Device::Stop().
  bool usb_completions_posted = false;
  ASSERT_EQ(async::PostTask(dispatcher(),
                            [this, &usb_completions_posted] {
                              std::thread usb_thread([this] {
                                EXPECT_TRUE(fake_usb()->SendHciEvent({0x01, 0x01, 0x02}));
                                EXPECT_TRUE(fake_usb()->SendOneBulkInResponse({0x04, 0x05}));
                                EXPECT_TRUE(fake_usb()->FailOneBulkInRequest(ZX_ERR_IO));
                              });
                              usb_thread.join();
                              usb_completions_posted = true;
                            }),
            ZX_OK);

  // StopDriver() runs the task above, then Device::Stop() (which shuts down EndpointClients and
  // clears dispatcher_alive_), and destroys Device. Draining the dispatcher then executes the
  // trailing completion/error tasks, which must see !*alive and exit safely.
  ASSERT_EQ(StopDriver().status_value(), ZX_OK);
  ASSERT_TRUE(usb_completions_posted);
  RunLoopUntilIdle();
  EXPECT_TRUE(received_event_packets().empty());
  EXPECT_TRUE(received_acl_packets().empty());
  EXPECT_FALSE(NodeRemoved());
}

// Verifies that Stop() completes cleanly even if the USB endpoint server holds onto an uncompleted
// request across CancelAll(), and that completing the held request afterwards is safely ignored
// because the EndpointClient channel is closed.
TEST_F(BtTransportUsbHciTransportProtocolTest, UnbindAndReleaseWithHeldRequestCompletesCleanly) {
  ConfigureSco(fhbt::ScoCodingFormat::kCvsd, fhbt::ScoEncoding::kBits8, fhbt::ScoSampleRate::kKhz8);
  RunLoopUntilIdle();
  fake_usb()->HangSco();

  std::vector<uint8_t> kPacket = {0x11};
  ASSERT_TRUE(sco_client_.has_value());
  sco_client_.value()
      ->Send(fidl::VectorView<uint8_t>::FromExternal(kPacket))
      .Then([](fidl::WireUnownedResult<fhbt::ScoConnection::Send>& result) {
        EXPECT_FALSE(result.ok());
      });
  RunLoopUntilIdle();
  std::optional<frequest::Request> in_flight_req = fake_usb()->TakeOneIsocOutRequest();
  ASSERT_TRUE(in_flight_req.has_value());

  ASSERT_EQ(StopDriver().status_value(), ZX_OK);

  // Completing the held request after StopDriver() must not touch the stopped Device (the Endpoint
  // channel has already been closed).
  (void)fake_usb()
      ->endpoint(fake_usb()->isoc_out_addr())
      .CompleteHeldOutRequest(std::move(*in_flight_req));
}

// Verifies end-to-end operation on a real background FDF SynchronizedDispatcher (where
// async::synchronization_checker checks FDF sequence IDs) with EndpointClient completions arriving
// on the driver's endpoint loop.
TEST(BtTransportUsbFdfDispatcherTest, RealFdfSynchronizedDispatcherWithBackgroundCompletions) {
  fdf_testing::BackgroundDriverTest<FixtureConfig> driver_test;

  FakeUsbDevice* fake_usb = nullptr;
  driver_test.RunInEnvironmentTypeContext([&](TestEnvironment& env) {
    fake_usb = &env.fake_usb();
    env.fake_usb().ConfigureDefaultDescriptors();
  });

  ASSERT_EQ(driver_test.StartDriver().status_value(), ZX_OK);

  // Connect an HciTransport client on the foreground dispatcher.
  struct HciEventCollector : public fidl::WireAsyncEventHandler<fhbt::HciTransport> {
    size_t events = 0;
    size_t acls = 0;
    void OnReceive(fhbt::wire::ReceivedPacket* packet) override {
      if (packet->Which() == fhbt::wire::ReceivedPacket::Tag::kEvent) {
        events++;
      } else if (packet->Which() == fhbt::wire::ReceivedPacket::Tag::kAcl) {
        acls++;
      }
    }
    void handle_unknown_event(fidl::UnknownEventMetadata<fhbt::HciTransport>) override { FAIL(); }
  } collector;

  zx::result<fidl::ClientEnd<fhbt::HciTransport>> client_end =
      driver_test.Connect<fhbt::HciService::HciTransport>();
  ASSERT_TRUE(client_end.is_ok());
  fidl::WireClient<fhbt::HciTransport> hci_client(
      std::move(*client_end), driver_test.runtime().GetForegroundDispatcher()->async_dispatcher(),
      &collector);

  // Round-trip a command so the HciTransport server binding is established on the driver
  // dispatcher before triggering USB completions.
  fidl::Arena arena;
  std::vector<uint8_t> kCmd = {0x01, 0x02, 0x03};
  bool cmd_replied = false;
  hci_client
      ->Send(
          fhbt::wire::SentPacket::WithCommand(arena, fidl::VectorView<uint8_t>::FromExternal(kCmd)))
      .Then([&](fidl::WireUnownedResult<fhbt::HciTransport::Send>& result) {
        ASSERT_TRUE(result.ok());
        cmd_replied = true;
      });
  driver_test.runtime().RunUntil([&] { return cmd_replied; });

  // Trigger USB completions from EndpointClient's background completion thread and verify the
  // driver marshals them onto the driver dispatcher.
  EXPECT_TRUE(fake_usb->SendHciEvent({0x01, 0x01, 0x02}));
  EXPECT_TRUE(fake_usb->SendOneBulkInResponse({0x04, 0x05}));

  // Wait for both marshaled packets to reach the FIDL client, then tear down the device cleanly.
  driver_test.runtime().RunUntil([&] { return collector.events == 1 && collector.acls == 1; });
  hci_client = {};
  driver_test.runtime().RunUntilIdle();

  ASSERT_EQ(driver_test.StopDriver().status_value(), ZX_OK);
  driver_test.RunInEnvironmentTypeContext([](TestEnvironment& env) { env.fake_usb().Unplug(); });
}

}  // namespace
