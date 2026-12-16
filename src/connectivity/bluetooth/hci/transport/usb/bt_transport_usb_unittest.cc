// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "bt_transport_usb.h"

#include <fidl/fuchsia.hardware.bluetooth/cpp/fidl.h>
#include <fuchsia/hardware/usb/cpp/banjo.h>
#include <lib/async/cpp/task.h>
#include <lib/async/cpp/wait.h>
#include <lib/async/dispatcher.h>
#include <lib/driver/compat/cpp/device_server.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/driver/runtime/testing/cpp/sync_helpers.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/fit/thread_checker.h>
#include <lib/sync/condition.h>
#include <lib/sync/mutex.h>

#include <atomic>
#include <chrono>
#include <mutex>
#include <thread>

#include <bind/fuchsia/cpp/bind.h>
#include <bind/fuchsia/usb/cpp/bind.h>
#include <gtest/gtest.h>
#include <usb/request-cpp.h>

#include "src/devices/usb/testing/descriptor-builder/descriptor-builder.h"

namespace {
namespace fhbt = fuchsia_hardware_bluetooth;
namespace fdescriptor = fuchsia_hardware_usb_descriptor;

constexpr uint16_t kVendorId = 1;
constexpr uint16_t kProductId = 2;
constexpr size_t kInterruptPacketSize = 255u;
constexpr uint16_t kScoMaxPacketSize = 255 + 3;  // payload + 3 bytes header
constexpr uint8_t kEventAndAclInterfaceNum = 0u;
constexpr uint8_t kIsocInterfaceNum = 1u;

using Request = usb::Request<void>;
using UnownedRequest = usb::BorrowedRequest<void>;
using UnownedRequestQueue = usb::BorrowedRequestQueue<void>;

// The test fixture initializes bt-transport-usb as a child device of FakeUsbDevice.
// FakeUsbDevice implements the ddk::UsbProtocol template interface. ddk::UsbProtocol forwards USB
// static function calls to the methods of this class.
class FakeUsbDevice : public ddk::UsbProtocol<FakeUsbDevice> {
 public:
  FakeUsbDevice() = default;
  explicit FakeUsbDevice(async_dispatcher_t* dispatcher) : dispatcher_(dispatcher) {}

  void set_dispatcher(async_dispatcher_t* dispatcher) { dispatcher_ = dispatcher; }

  void set_device_descriptor(usb::DeviceDescriptorBuilder& dev_builder) {
    device_descriptor_data_ = dev_builder.Generate();
  }

  void set_config_descriptor(usb::ConfigurationBuilder& config_builder) {
    config_descriptor_data_ = config_builder.Generate();
  }

  void ConfigureDefaultDescriptors(bool with_sco = true) {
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
    interrupt_endpoint_builder.set_max_packet_size(kInterruptPacketSize);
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
  }

  void Unplug() {
    std::scoped_lock lock(mutex_);
    unplugged_ = true;

    // All requests should have completed or been canceled before unplugging the USB device.
    ZX_ASSERT(bulk_out_requests_.is_empty());
    ZX_ASSERT(bulk_in_requests_.is_empty());
    ZX_ASSERT(interrupt_requests_.is_empty());
    ZX_ASSERT(isoc_in_requests_.is_empty());
  }

  void HangSco() {
    std::scoped_lock lock(mutex_);
    hanging_sco_ = true;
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

  int isoc_out_canceled_count() const {
    std::scoped_lock lock(mutex_);
    return isoc_out_canceled_count_;
  }

  std::vector<std::vector<uint8_t>> received_command_packets() const {
    std::scoped_lock lock(mutex_);
    return cmd_packets_;
  }

  std::vector<std::vector<uint8_t>> received_acl_packets() const {
    std::scoped_lock lock(mutex_);
    return acl_packets_;
  }

  std::vector<std::vector<uint8_t>> received_sco_packets() const {
    std::scoped_lock lock(mutex_);
    return sco_packets_;
  }

  // ddk::UsbProtocol methods:

  // Called by bt-transport-usb to send command packets.
  // UsbControlOut may be called by the read thread.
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

  // UsbRequestQueue may be called from any thread (dispatcher or USB completion thread).
  void UsbRequestQueue(usb_request_t* usb_request,
                       const usb_request_complete_callback_t* complete_cb) {
    std::scoped_lock lock(mutex_);
    if (unplugged_) {
      usb_request_complete_callback_t cb = *complete_cb;
      async::PostTask(dispatcher_, [usb_request, cb] {
        usb_request_complete(usb_request, ZX_ERR_IO_NOT_PRESENT, /*actual=*/0, &cb);
      });
      return;
    }

    UnownedRequest request(usb_request, *complete_cb, sizeof(usb_request_t));

    if (request.request()->header.ep_address == bulk_in_addr_) {
      ZX_ASSERT(bulk_in_enabled_);
      bulk_in_requests_.push(std::move(request));
      return;
    }

    // If the request is for an ACL packet write, copy the data and complete the request.
    if (request.request()->header.ep_address == bulk_out_addr_) {
      ZX_ASSERT(bulk_out_enabled_);
      if (hanging_acl_) {
        bulk_out_requests_.push(std::move(request));
        return;
      }
      std::vector<uint8_t> packet(request.request()->header.length);
      ssize_t actual_bytes_copied = request.CopyFrom(packet.data(), packet.size(), /*offset=*/0);
      EXPECT_EQ(actual_bytes_copied, static_cast<ssize_t>(packet.size()));
      acl_packets_.push_back(std::move(packet));
      async::PostTask(dispatcher_, [request = std::move(request), actual_bytes_copied]() mutable {
        request.Complete(ZX_OK, /*actual=*/actual_bytes_copied);
      });
      return;
    }

    if (isoc_in_addr_ && request.request()->header.ep_address == *isoc_in_addr_) {
      ZX_ASSERT(isoc_in_enabled_);
      ZX_ASSERT_MSG(isoc_interface_alt_ != 0,
                    "requests must not be sent to isoc interface with alt setting 0");
      isoc_in_requests_.push(std::move(request));
      return;
    }

    if (isoc_out_addr_ && request.request()->header.ep_address == *isoc_out_addr_) {
      ZX_ASSERT(isoc_out_enabled_);
      ZX_ASSERT_MSG(isoc_interface_alt_ != 0,
                    "requests must not be sent to isoc interface with alt setting 0");

      if (hanging_sco_) {
        isoc_out_requests_.push(std::move(request));
        return;
      }

      std::vector<uint8_t> packet(request.request()->header.length);
      ssize_t actual_bytes_copied = request.CopyFrom(packet.data(), packet.size(), /*offset=*/0);
      EXPECT_EQ(actual_bytes_copied, static_cast<ssize_t>(packet.size()));
      sco_packets_.push_back(std::move(packet));
      async::PostTask(dispatcher_, [request = std::move(request), actual_bytes_copied]() mutable {
        request.Complete(ZX_OK, /*actual=*/actual_bytes_copied);
      });
      return;
    }

    if (request.request()->header.ep_address == interrupt_addr_) {
      ZX_ASSERT(interrupt_enabled_);
      interrupt_requests_.push(std::move(request));
      return;
    }

    fdf::error("FakeUsbDevice: received request for unknown endpoint");
    async::PostTask(dispatcher_, [request = std::move(request)]() mutable {
      request.Complete(ZX_ERR_IO_NOT_PRESENT, /*actual=*/0);
    });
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
    UnownedRequestQueue canceled;
    {
      std::scoped_lock lock(mutex_);
      if (bulk_in_addr_ && ep_address == *bulk_in_addr_) {
        canceled = std::move(bulk_in_requests_);
      } else if (bulk_out_addr_ && ep_address == *bulk_out_addr_) {
        canceled = std::move(bulk_out_requests_);
      } else if (interrupt_addr_ && ep_address == *interrupt_addr_) {
        canceled = std::move(interrupt_requests_);
      } else if (isoc_in_addr_ && isoc_in_addr_.value() == ep_address) {
        isoc_in_canceled_count_++;
        canceled = std::move(isoc_in_requests_);
      } else if (isoc_out_addr_ && isoc_out_addr_.value() == ep_address) {
        isoc_out_canceled_count_++;
        canceled = std::move(isoc_out_requests_);
      } else {
        return ZX_ERR_NOT_SUPPORTED;
      }
    }
    canceled.CompleteAll(ZX_ERR_CANCELED, 0);
    return ZX_OK;
  }

  uint64_t UsbGetCurrentFrame() { return 0; }

  size_t UsbGetRequestSize() { return UnownedRequest::RequestSize(sizeof(usb_request_t)); }

  void StallOneBulkInRequest() { FailOneBulkInRequest(ZX_ERR_IO_INVALID); }

  bool FailOneBulkInRequest(zx_status_t status) {
    std::optional<usb::BorrowedRequest<>> value;
    {
      std::scoped_lock lock(mutex_);
      value = bulk_in_requests_.pop();
    }

    if (!value) {
      return false;
    }
    value->Complete(status, /*actual=*/0);
    return true;
  }

  void StallOneIsocInRequest() {
    std::optional<usb::BorrowedRequest<>> value;
    {
      std::scoped_lock lock(mutex_);
      value = isoc_in_requests_.pop();
    }
    if (!value) {
      return;
    }
    value->Complete(ZX_ERR_IO_INVALID, /*actual=*/0);
  }

  // Sends 1 ACL data packet.
  // Returns true if a response was sent.
  bool SendOneBulkInResponse(std::vector<uint8_t> buffer) {
    std::optional<usb::BorrowedRequest<>> req;
    {
      std::scoped_lock lock(mutex_);
      req = bulk_in_requests_.pop();
    }

    if (!req) {
      return false;
    }

    // Copy data into the request's VMO. The request must have been allocated with a large enough
    // VMO (usb_request_alloc's data_size parameter). bt-transport-usb currently uses the max ACL
    // frame size for the data_size.
    ssize_t actual_copy_size = req->CopyTo(buffer.data(), buffer.size(), /*offset=*/0);
    EXPECT_EQ(actual_copy_size, static_cast<ssize_t>(buffer.size()));
    // This calls the request callback and sets response.status and response.actual.
    req->Complete(ZX_OK, /*actual=*/actual_copy_size);

    return true;
  }

  bool CompleteOneBulkOutRequest() {
    std::optional<usb::BorrowedRequest<>> req;
    {
      std::scoped_lock lock(mutex_);
      req = bulk_out_requests_.pop();
    }
    if (!req) {
      return false;
    }
    CompleteOutRequest(std::move(*req), acl_packets_);
    return true;
  }

  std::optional<usb::BorrowedRequest<>> TakeOneIsocOutRequest() {
    std::scoped_lock lock(mutex_);
    return isoc_out_requests_.pop();
  }

  void CompleteIsocOutRequest(usb::BorrowedRequest<> req) {
    CompleteOutRequest(std::move(req), sco_packets_);
  }

  bool CompleteOneIsocOutRequest() {
    std::optional<usb::BorrowedRequest<>> req = TakeOneIsocOutRequest();
    if (!req) {
      return false;
    }
    CompleteIsocOutRequest(std::move(*req));
    return true;
  }

  // Sends 1 SCO data packet.
  // Returns true if a response was sent.
  bool SendOneIsocInResponse(std::vector<uint8_t> buffer) {
    std::optional<usb::BorrowedRequest<>> req;
    {
      std::scoped_lock lock(mutex_);
      req = isoc_in_requests_.pop();
    }

    if (!req) {
      return false;
    }

    // Copy data into the request's VMO. The request must have been allocated with a large enough
    // VMO (usb_request_alloc's data_size parameter). bt-transport-usb currently uses the max SCO
    // frame size for the data_size.
    ssize_t actual_copy_size = req->CopyTo(buffer.data(), buffer.size(), /*offset=*/0);
    EXPECT_EQ(actual_copy_size, static_cast<ssize_t>(buffer.size()));
    // This calls the request callback and sets response.status and response.actual.
    req->Complete(ZX_OK, /*actual=*/actual_copy_size);
    return true;
  }

  // The first even chunk buffer should be at least 2 bytes, and must specify an accurate
  // parameter_total_size (second byte).
  // Returns true if a response was sent.
  bool SendHciEvent(const std::vector<uint8_t>& buffer) {
    std::optional<usb::BorrowedRequest<>> req;
    {
      std::scoped_lock lock(mutex_);
      req = interrupt_requests_.pop();
    }

    if (!req) {
      return false;
    }

    // Copy data into the request's VMO. The request must have been allocated with a large enough
    // VMO (usb_request_alloc's data_size parameter).
    ssize_t actual_copy_size = req->CopyTo(buffer.data(), buffer.size(), /*offset=*/0);
    EXPECT_EQ(actual_copy_size, static_cast<ssize_t>(buffer.size()));
    // This calls the request callback and sets response.status and response.actual.
    req->Complete(ZX_OK, /*actual=*/actual_copy_size);

    return true;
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
  void CompleteOutRequest(usb::BorrowedRequest<> req,
                          std::vector<std::vector<uint8_t>>& packet_sink) {
    std::vector<uint8_t> packet(req.request()->header.length);
    ssize_t actual_bytes_copied = req.CopyFrom(packet.data(), packet.size(), /*offset=*/0);
    EXPECT_EQ(actual_bytes_copied, static_cast<ssize_t>(packet.size()));
    {
      std::scoped_lock lock(mutex_);
      packet_sink.push_back(std::move(packet));
    }
    req.Complete(ZX_OK, /*actual=*/actual_bytes_copied);
  }

  async_dispatcher_t* dispatcher_ = nullptr;
  mutable std::mutex mutex_;

  bool unplugged_ = false;
  // Put the usb driver into a state that ignores requests.
  bool hanging_sco_ = false;
  bool hanging_acl_ = false;

  // Command packets received from bt-transport-usb.
  std::vector<std::vector<uint8_t>> cmd_packets_;

  // Outbound ACL packets received from bt-transport-usb.
  std::vector<std::vector<uint8_t>> acl_packets_;

  // Outbound SCO packets received from bt-transport-usb.
  std::vector<std::vector<uint8_t>> sco_packets_;

  // ACL data in/out requests.
  UnownedRequestQueue bulk_in_requests_;
  UnownedRequestQueue bulk_out_requests_;

  // Requests for HCI events
  UnownedRequestQueue interrupt_requests_;

  // Inbound SCO requests.
  UnownedRequestQueue isoc_in_requests_;
  UnownedRequestQueue isoc_out_requests_;

  std::vector<uint8_t> device_descriptor_data_;
  std::vector<uint8_t> config_descriptor_data_;
  std::optional<uint8_t> bulk_in_addr_;
  bool bulk_in_enabled_ = false;
  std::optional<uint8_t> bulk_out_addr_;
  bool bulk_out_enabled_ = false;
  std::optional<uint8_t> isoc_out_addr_;
  bool isoc_out_enabled_ = false;
  int isoc_out_canceled_count_ = 0;
  std::optional<uint8_t> isoc_in_addr_;
  bool isoc_in_enabled_ = false;
  int isoc_in_canceled_count_ = 0;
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
    return zx::make_result(
        compat_server_.Serve(fdf::Dispatcher::GetCurrent()->async_dispatcher(), &to_driver_vfs));
  }

  FakeUsbDevice& fake_usb() { return fake_usb_device_; }

 private:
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
    async_dispatcher_t* fg_dispatcher = dispatcher();
    driver_test().RunInEnvironmentTypeContext([this, fg_dispatcher](TestEnvironment& env) {
      fake_usb_ = &env.fake_usb();
      env.fake_usb().set_dispatcher(fg_dispatcher);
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
    RunLoopUntilIdle();
    sco_client_.reset();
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
  void SetUp() override {
    async_dispatcher_t* fg_dispatcher = fdf::Dispatcher::GetCurrent()->async_dispatcher();
    driver_test_.RunInEnvironmentTypeContext(
        [fg_dispatcher](TestEnvironment& env) { env.fake_usb().set_dispatcher(fg_dispatcher); });
  }

  fdf_testing::ForegroundDriverTest<FixtureConfig>& driver_test() { return driver_test_; }

 private:
  fdf_testing::ForegroundDriverTest<FixtureConfig> driver_test_;
};

// This tests the test fixture setup and teardown.
TEST_F(BtTransportUsbTest, Lifecycle) {}

TEST_F(BtTransportUsbTest, IgnoresStalledRequest) {
  driver_test().RunInEnvironmentTypeContext(
      [](TestEnvironment& env) { env.fake_usb().StallOneBulkInRequest(); });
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

TEST_F(BtTransportUsbHciTransportProtocolTest, ReceiveManySmallHciEvents) {
  std::vector<uint8_t> kEventBuffer = {
      0x01,  // arbitrary event code
      0x01,  // parameter_total_size
      0x02   // arbitrary parameter
  };
  const int kNumEvents = 50;

  for (int i = 0; i < kNumEvents; i++) {
    ASSERT_TRUE(driver_test().RunInEnvironmentTypeContext<bool>(
        [&](TestEnvironment& env) { return env.fake_usb().SendHciEvent(kEventBuffer); }));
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
    ASSERT_TRUE(driver_test().RunInEnvironmentTypeContext<bool>(
        [&](TestEnvironment& env) { return env.fake_usb().SendHciEvent(kEventBuffer); }));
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

  ASSERT_TRUE(driver_test().RunInEnvironmentTypeContext<bool>(
      [&](TestEnvironment& env) { return env.fake_usb().SendHciEvent(kEventBuffer); }));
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
    EXPECT_TRUE(driver_test().RunInEnvironmentTypeContext<bool>(
        [&](TestEnvironment& env) { return env.fake_usb().SendHciEvent(kPart1); }));
    EXPECT_TRUE(driver_test().RunInEnvironmentTypeContext<bool>(
        [&](TestEnvironment& env) { return env.fake_usb().SendHciEvent(kPart2); }));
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
  std::vector<std::vector<uint8_t>> cmd_packets =
      driver_test().RunInEnvironmentTypeContext<std::vector<std::vector<uint8_t>>>(
          [](TestEnvironment& env) { return env.fake_usb().received_command_packets(); });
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
    EXPECT_TRUE(driver_test().RunInEnvironmentTypeContext<bool>(
        [&](TestEnvironment& env) { return env.fake_usb().SendOneBulkInResponse(kAclBuffer); }));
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
        .Then([](fidl::WireUnownedResult<fhbt::HciTransport::Send>& result) {
          ASSERT_TRUE(result.ok());
        });
  }
  RunLoopUntilIdle();

  std::vector<std::vector<uint8_t>> packets =
      driver_test().RunInEnvironmentTypeContext<std::vector<std::vector<uint8_t>>>(
          [](TestEnvironment& env) { return env.fake_usb().received_acl_packets(); });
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

TEST_F(BtTransportUsbHciTransportProtocolTest, SendManyScoPackets) {
  ConfigureSco(fhbt::ScoCodingFormat::kCvsd, fhbt::ScoEncoding::kBits8, fhbt::ScoSampleRate::kKhz8);
  RunLoopUntilIdle();
  EXPECT_EQ(driver_test().RunInEnvironmentTypeContext<uint8_t>(
                [](TestEnvironment& env) { return env.fake_usb().isoc_interface_alt(); }),
            1);
  const uint8_t kNumPackets = 8;
  for (uint8_t i = 0; i < kNumPackets; i++) {
    std::vector<uint8_t> kScoPacket = {i};

    auto packet_view = fidl::VectorView<uint8_t>::FromExternal(kScoPacket);
    sco_client_.value()
        ->Send(packet_view)
        .Then([](fidl::WireUnownedResult<fhbt::ScoConnection::Send>& result) {
          ASSERT_TRUE(result.ok());
        });
  }

  // Completes USB requests.
  RunLoopUntilIdle();

  std::vector<std::vector<uint8_t>> sco_packets =
      driver_test().RunInEnvironmentTypeContext<std::vector<std::vector<uint8_t>>>(
          [](TestEnvironment& env) { return env.fake_usb().received_sco_packets(); });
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
  EXPECT_EQ(driver_test().RunInEnvironmentTypeContext<uint8_t>(
                [](TestEnvironment& env) { return env.fake_usb().isoc_interface_alt(); }),
            1);

  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) { env.fake_usb().HangSco(); });

  const uint8_t kNumPackets = 9;
  for (uint8_t i = 0; i < kNumPackets; i++) {
    std::vector<uint8_t> kScoPacket = {i};

    auto packet_view = fidl::VectorView<uint8_t>::FromExternal(kScoPacket);
    sco_client_.value()
        ->Send(packet_view)
        .Then([](fidl::WireUnownedResult<fhbt::ScoConnection::Send>& result) {
          // The completers of all the packets will never be called since the driver won't
          // process the data in queue, and the completers will all be closed when the server end of
          // SCO connection is closed.
          ASSERT_FALSE(result.ok());
        });
  }

  // Complete any requests.
  RunLoopUntilIdle();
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
    EXPECT_TRUE(driver_test().RunInEnvironmentTypeContext<bool>([&](TestEnvironment& env) {
      return env.fake_usb().SendOneIsocInResponse(kScoBufferChunk0);
    }));
    EXPECT_TRUE(driver_test().RunInEnvironmentTypeContext<bool>([&](TestEnvironment& env) {
      return env.fake_usb().SendOneIsocInResponse(kScoBufferChunk1);
    }));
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

    auto packet_view = fidl::VectorView<uint8_t>::FromExternal(kScoPacket);
    sco_client_.value()
        ->Send(packet_view)
        .Then([](fidl::WireUnownedResult<fhbt::ScoConnection::Send>& result) {
          ASSERT_TRUE(result.ok());
        });

    RunLoopUntilIdle();

    std::vector<std::vector<uint8_t>> sco_packets =
        driver_test().RunInEnvironmentTypeContext<std::vector<std::vector<uint8_t>>>(
            [](TestEnvironment& env) { return env.fake_usb().received_sco_packets(); });
    ASSERT_EQ(sco_packets.size(), 1U);
    EXPECT_EQ(sco_packets[0], std::vector<uint8_t>{1});
  }

  StopScoConnection();
  RunLoopUntilIdle();

  // Establish a new ScoConnection with the driver.
  ConfigureSco(fhbt::ScoCodingFormat::kCvsd, fhbt::ScoEncoding::kBits8, fhbt::ScoSampleRate::kKhz8);

  // Send Another SCO packet and make sure it's received.
  {
    std::vector<uint8_t> kScoPacket = {2};

    auto packet_view = fidl::VectorView<uint8_t>::FromExternal(kScoPacket);
    sco_client_.value()
        ->Send(packet_view)
        .Then([](fidl::WireUnownedResult<fhbt::ScoConnection::Send>& result) {
          ASSERT_TRUE(result.ok());
        });

    RunLoopUntilIdle();

    std::vector<std::vector<uint8_t>> sco_packets =
        driver_test().RunInEnvironmentTypeContext<std::vector<std::vector<uint8_t>>>(
            [](TestEnvironment& env) { return env.fake_usb().received_sco_packets(); });
    ASSERT_EQ(sco_packets.size(), 2U);
    EXPECT_EQ(sco_packets[1], std::vector<uint8_t>{2});
  }
}

// Verifies that USB completions invoked on non-dispatcher threads safely marshal all FIDL
// binding, snoop, and completer operations onto the driver dispatcher.
TEST_F(BtTransportUsbHciTransportProtocolTest, UsbCompletionsOnBackgroundThreads) {
  // Configure SCO and hold outbound ACL/SCO USB requests so we can complete them from a background
  // thread below.
  ConfigureSco(fhbt::ScoCodingFormat::kCvsd, fhbt::ScoEncoding::kBits8, fhbt::ScoSampleRate::kKhz8);
  RunLoopUntilIdle();

  fake_usb()->HangAcl();
  fake_usb()->HangSco();

  // Queue one outbound ACL packet and one outbound SCO packet and confirm their FIDL Send() calls
  // remain pending while the USB writes are held.
  fidl::Arena arena;
  std::vector<uint8_t> kAclOut = {0x10, 0x20, 0x30};
  bool acl_write_replied = false;
  hci_transport_client_
      ->Send(
          fhbt::wire::SentPacket::WithAcl(arena, fidl::VectorView<uint8_t>::FromExternal(kAclOut)))
      .Then([&](fidl::WireUnownedResult<fhbt::HciTransport::Send>& result) {
        ASSERT_TRUE(result.ok());
        acl_write_replied = true;
      });

  std::vector<uint8_t> kScoOut = {0x40, 0x50};
  bool sco_write_replied = false;
  ASSERT_TRUE(sco_client_.has_value());
  sco_client_.value()
      ->Send(fidl::VectorView<uint8_t>::FromExternal(kScoOut))
      .Then([&](fidl::WireUnownedResult<fhbt::ScoConnection::Send>& result) {
        ASSERT_TRUE(result.ok());
        sco_write_replied = true;
      });
  RunLoopUntilIdle();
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
  RunLoopUntilIdle();

  EXPECT_TRUE(acl_write_replied);
  EXPECT_TRUE(sco_write_replied);

  ASSERT_EQ(received_event_packets().size(), 2u);
  EXPECT_EQ(received_event_packets()[0], kEventPacket);
  EXPECT_EQ(received_event_packets()[1], kEventPacket);
  ASSERT_EQ(snoop_received_event_packets().size(), 2u);

  ASSERT_EQ(received_acl_packets().size(), 1u);
  EXPECT_EQ(received_acl_packets()[0], kAclIn);
  ASSERT_EQ(snoop_received_acl_packets().size(), 1u);
  ASSERT_EQ(snoop_sent_acl_packets().size(), 1u);
  EXPECT_EQ(snoop_sent_acl_packets()[0], kAclOut);

  ASSERT_EQ(received_sco_packets().size(), 1u);
  EXPECT_EQ(received_sco_packets()[0], kScoIn);
  ASSERT_EQ(snoop_received_sco_packets().size(), 1u);
  ASSERT_EQ(snoop_sent_sco_packets().size(), 1u);
  EXPECT_EQ(snoop_sent_sco_packets()[0], kScoOut);
}

// Stress-tests concurrent USB completions on a background thread while the dispatcher thread
// actively processes FIDL events, acknowledges snoop packets, and reconnects the snoop client.
TEST_F(BtTransportUsbHciTransportProtocolTest, ConcurrentUsbCompletionsAndSnoopReconnection) {
  const std::vector<uint8_t> kEvent = {0x01, 0x01, 0x02};
  const std::vector<uint8_t> kAcl = {0x04, 0x05};
  constexpr int kIterations = 40;
  std::atomic_bool reconnected = false;
  std::atomic_bool done = false;

  // Stream HCI event and ACL completions from a background USB thread, pausing midway until at
  // least one snoop reconnect completes so traffic overlaps both before and after reconnection.
  std::thread usb_thread([&] {
    for (int i = 0; i < kIterations; i++) {
      if (i == kIterations / 2) {
        while (!reconnected.load()) {
          std::this_thread::yield();
        }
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
      reconnected.store(true);
    }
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
  RunLoopUntilIdle();
  EXPECT_EQ(failed_sends, kAclWriteReqCount);
  EXPECT_EQ(snoop_sent_acl_packets().size(), kAclWriteReqCount);

  // Reconnect a new HciTransport client and confirm it can send ACL packets cleanly using the
  // recycled write requests and drained completer queue.
  fake_usb()->UnhangAcl();
  hci_transport_client_ = {};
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
  RunLoopUntilIdle();
  EXPECT_TRUE(new_send_ok);
  EXPECT_EQ(snoop_sent_acl_packets().size(), kAclWriteReqCount + 1);
}

// Verifies that closing a ScoConnection while a SCO write is in flight still pops the closed
// connection's callback after sco_connection_server_ resets, rather than stranding it for a
// subsequent ScoConnection.
TEST_F(BtTransportUsbHciTransportProtocolTest, ScoCloseWithInFlightWriteDrainsCallbackQueue) {
  // Configure SCO connection #1, hold outbound SCO writes, and pop the in-flight USB request out of
  // FakeUsbDevice so UsbCancelAll() in OnScoStop() does not cancel it prematurely.
  ConfigureSco(fhbt::ScoCodingFormat::kCvsd, fhbt::ScoEncoding::kBits8, fhbt::ScoSampleRate::kKhz8);
  RunLoopUntilIdle();
  fake_usb()->HangSco();

  std::vector<uint8_t> kPacket1 = {0x11};
  bool conn1_ok = true;
  ASSERT_TRUE(sco_client_.has_value());
  sco_client_.value()
      ->Send(fidl::VectorView<uint8_t>::FromExternal(kPacket1))
      .ThenExactlyOnce([&](fidl::WireUnownedResult<fhbt::ScoConnection::Send>& result) {
        conn1_ok = result.ok();
      });
  RunLoopUntilIdle();
  std::optional<usb::BorrowedRequest<>> in_flight_req = fake_usb()->TakeOneIsocOutRequest();
  ASSERT_TRUE(in_flight_req.has_value());

  // Stop connection #1 while its USB write is in flight: Stop() schedules
  // sco_connection_server_.reset() ahead of the write completion and waits for the write to finish.
  ASSERT_TRUE(sco_client_.has_value());
  ASSERT_TRUE(sco_client_.value()->Stop().ok());
  [[maybe_unused]] auto unused_client_end = sco_client_.value().UnbindMaybeGetEndpoint();
  sco_client_.reset();

  // Wait for OnScoStop() to call UsbCancelAll() on the ISOC out endpoint, then complete the held
  // write from a background thread so OnScoStop() unblocks and the posted completion drains
  // connection #1's stale callback.
  std::thread usb_thread1([&] {
    while (fake_usb()->isoc_out_canceled_count() == 0) {
      std::this_thread::yield();
    }
    fake_usb()->CompleteIsocOutRequest(std::move(*in_flight_req));
  });
  RunLoopUntilIdle();
  usb_thread1.join();
  EXPECT_FALSE(conn1_ok);
  EXPECT_EQ(snoop_sent_sco_packets().size(), 1u);

  // Attach connection #2 and queue a new hung SCO write.
  ConfigureSco(fhbt::ScoCodingFormat::kCvsd, fhbt::ScoEncoding::kBits8, fhbt::ScoSampleRate::kKhz8);
  RunLoopUntilIdle();
  ASSERT_TRUE(sco_client_.has_value());

  bool conn2_replied = false;
  std::vector<uint8_t> kPacket2 = {0x22};
  sco_client_.value()
      ->Send(fidl::VectorView<uint8_t>::FromExternal(kPacket2))
      .Then([&](fidl::WireUnownedResult<fhbt::ScoConnection::Send>& result) {
        ASSERT_TRUE(result.ok());
        conn2_replied = true;
      });
  RunLoopUntilIdle();
  EXPECT_FALSE(conn2_replied);

  // Complete connection #2's write on a background thread and verify its Send() replies directly
  // (confirming connection #1's callback was not left stranded at the head of the queue).
  std::thread usb_thread2([&] { EXPECT_TRUE(fake_usb()->CompleteOneIsocOutRequest()); });
  usb_thread2.join();
  RunLoopUntilIdle();
  EXPECT_TRUE(conn2_replied);
  EXPECT_EQ(snoop_sent_sco_packets().size(), 2u);
}

// Verifies that a USB response error on a background thread marshals device removal onto the
// driver dispatcher rather than calling it directly on the USB completion thread.
TEST_F(BtTransportUsbHciTransportProtocolTest,
       UsbResponseErrorFromBackgroundThreadMarshalsRemoveToDispatcher) {
  // Fail a bulk-in USB request on a background thread and confirm the node is not removed
  // synchronously on the USB completion thread.
  std::thread usb_thread([&] { EXPECT_TRUE(fake_usb()->FailOneBulkInRequest(ZX_ERR_IO)); });
  usb_thread.join();
  driver_test().RunInNodeContext([](fdf_testing::TestNode& node) { EXPECT_TRUE(node.HasNode()); });

  // Run the driver dispatcher and confirm the posted removal task drops the node.
  RunLoopUntilIdle();
  driver_test().runtime().RunUntil([&] {
    return !driver_test().RunInNodeContext<bool>(
        [](fdf_testing::TestNode& node) { return node.HasNode(); });
  });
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

  // StopDriver() runs the task above, then Device::Stop() (which clears dispatcher_alive_), and
  // returns. Draining the dispatcher then executes the trailing completion/error tasks, which must
  // see !*alive and exit without touching the stopped driver.
  ASSERT_EQ(StopDriver().status_value(), ZX_OK);
  ASSERT_TRUE(usb_completions_posted);
  RunLoopUntilIdle();
  EXPECT_TRUE(received_event_packets().empty());
  EXPECT_TRUE(received_acl_packets().empty());
  driver_test().RunInNodeContext([](fdf_testing::TestNode& node) { EXPECT_TRUE(node.HasNode()); });
}

// Verifies that Stop() waits for an in-flight USB request that remains outstanding past
// usb_cancel_all() and finishes stopping once that request completes on a background thread.
TEST_F(BtTransportUsbHciTransportProtocolTest, ReleaseWaitsForInFlightUsbRequest) {
  // Configure SCO, hang outbound SCO writes, and pop one in-flight USB request out of FakeUsbDevice
  // so it remains outstanding when Stop() runs.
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
  std::optional<usb::BorrowedRequest<>> in_flight_req = fake_usb()->TakeOneIsocOutRequest();
  ASSERT_TRUE(in_flight_req.has_value());

  // Complete the held request from a background thread once Stop() has called UsbCancelAll() on the
  // ISOC out endpoint and is blocked waiting for pending_request_count_ to reach 0.
  std::atomic<bool> stopped = false;
  std::thread usb_thread([&] {
    while (fake_usb()->isoc_out_canceled_count() == 0) {
      std::this_thread::yield();
    }
    std::this_thread::sleep_for(std::chrono::milliseconds(10));
    EXPECT_FALSE(stopped.load());
    fake_usb()->CompleteIsocOutRequest(std::move(*in_flight_req));
  });

  // Block in StopDriver() until usb_thread completes the held request, then confirm cleanup.
  ASSERT_EQ(StopDriver().status_value(), ZX_OK);
  stopped.store(true);
  usb_thread.join();
}

// Verifies end-to-end operation on a real background FDF SynchronizedDispatcher (where
// async::synchronization_checker checks FDF sequence IDs) when USB completions run on a second
// background FDF dispatcher with a distinct FDF sequence ID (matching usb-bus's
// callback_dispatcher_ in production).
TEST(BtTransportUsbFdfDispatcherTest, RealFdfSynchronizedDispatcherWithBackgroundCompletions) {
  fdf_testing::BackgroundDriverTest<FixtureConfig> driver_test;
  fdf::UnownedSynchronizedDispatcher usb_dispatcher =
      driver_test.runtime().StartBackgroundDispatcher();

  FakeUsbDevice* fake_usb = nullptr;
  driver_test.RunInEnvironmentTypeContext([&](TestEnvironment& env) {
    fake_usb = &env.fake_usb();
    env.fake_usb().set_dispatcher(usb_dispatcher->async_dispatcher());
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
  driver_test.runtime().RunUntil([&] { return cmd_replied; }, zx::duration::infinite());

  // Trigger USB completions from usb_dispatcher (a distinct FDF sequence ID, matching usb-bus's
  // callback_dispatcher_ in production) and verify the driver marshals them onto the driver
  // dispatcher.
  ASSERT_EQ(fdf::RunOnDispatcherSync(usb_dispatcher->async_dispatcher(),
                                     [&] {
                                       EXPECT_TRUE(fake_usb->SendHciEvent({0x01, 0x01, 0x02}));
                                       EXPECT_TRUE(fake_usb->SendOneBulkInResponse({0x04, 0x05}));
                                     })
                .status_value(),
            ZX_OK);

  // Wait for both marshaled packets to reach the FIDL client, then tear down the device cleanly.
  driver_test.runtime().RunUntil([&] { return collector.events == 1 && collector.acls == 1; },
                                 zx::duration::infinite());
  hci_client = {};

  ASSERT_EQ(driver_test.StopDriver().status_value(), ZX_OK);
  driver_test.RunInEnvironmentTypeContext([](TestEnvironment& env) { env.fake_usb().Unplug(); });
}

}  // namespace
