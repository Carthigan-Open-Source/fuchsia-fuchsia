// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/connectivity/ethernet/drivers/usb-cdc-ecm/usb-cdc-ecm.h"

#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.request/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/test_base.h>
#include <fuchsia/hardware/ethernet/cpp/banjo.h>
#include <fuchsia/hardware/usb/composite/c/banjo.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async/cpp/task.h>
#include <lib/driver/compat/cpp/compat.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/driver/testing/cpp/scoped_global_logger.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
#include <lib/sync/completion.h>
#include <lib/zx/vmo.h>
#include <zircon/compiler.h>
#include <zircon/errors.h>
#include <zircon/status.h>
#include <zircon/syscalls.h>
#include <zircon/time.h>
#include <zircon/types.h>

#include <algorithm>
#include <array>
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <deque>
#include <functional>
#include <initializer_list>
#include <latch>
#include <map>
#include <memory>
#include <mutex>
#include <optional>
#include <span>
#include <string>
#include <thread>
#include <tuple>
#include <unordered_map>
#include <utility>
#include <vector>

#include <fbl/auto_lock.h>
#include <fbl/mutex.h>
#include <gtest/gtest.h>
#include <usb/cdc.h>
#include <usb/descriptors.h>

#include "src/lib/testing/predicates/status.h"
#include "usb-cdc-ecm-lib.h"

namespace {
namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace fendpoint = fuchsia_hardware_usb_endpoint;
namespace frequest = fuchsia_hardware_usb_request;

std::vector<uint8_t> BuildDefaultMacStringDescriptor() {
  const size_t expected_str_size = sizeof(usb_string_descriptor_t) + ETH_MAC_SIZE * 4;
  std::vector<uint8_t> out(expected_str_size);
  usb_string_descriptor_t usb_str = {
      .b_length = static_cast<uint8_t>(expected_str_size),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kString),
  };
  memcpy(out.data(), &usb_str, sizeof(usb_string_descriptor_t));
  uint8_t* ptr = out.data() + sizeof(usb_string_descriptor_t);
  for (size_t i = 0; i < ETH_MAC_SIZE; i++) {
    memcpy(ptr, "F\0F\0", 4);
    ptr += 4;
  }
  return out;
}

class FakeParserUsbServer : public fidl::testing::TestBase<fuchsia_hardware_usb::Usb> {
 public:
  void Bind(async_dispatcher_t* dispatcher, fidl::ServerEnd<fuchsia_hardware_usb::Usb> server) {
    binding_.emplace(dispatcher, std::move(server), this, fidl::kIgnoreBindingClosure);
  }

  void Unbind() { binding_.reset(); }

  void SetDescriptors(std::vector<uint8_t> descriptors) {
    std::scoped_lock lock(mutex_);
    descriptors_ = std::move(descriptors);
  }

  void SetMacStringResponse(std::optional<std::vector<uint8_t>> response) {
    std::scoped_lock lock(mutex_);
    mac_string_response_ = std::move(response);
  }

  uint16_t last_control_out_index() const {
    std::scoped_lock lock(mutex_);
    return last_control_out_index_;
  }

  void GetDescriptors(GetDescriptorsCompleter::Sync& completer) override {
    std::scoped_lock lock(mutex_);
    completer.Reply(fit::ok(descriptors_));
  }

  void ControlTransfer(ControlTransferRequest& request,
                       ControlTransferCompleter::Sync& completer) override {
    const fdescriptor::UsbSetup& setup = request.setup();
    if (usb_request_is_in(setup.bm_request_type())) {
      if (!request.write_data().empty() ||
          setup.b_request() != fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor)) {
        completer.Reply(fit::as_error(ZX_ERR_INTERNAL));
        return;
      }
      std::optional<std::vector<uint8_t>> custom_response;
      {
        std::scoped_lock lock(mutex_);
        custom_response = mac_string_response_;
      }
      if (custom_response.has_value()) {
        completer.Reply(fit::ok(std::move(*custom_response)));
        return;
      }
      std::vector<uint8_t> mac_str = BuildDefaultMacStringDescriptor();
      if (setup.w_length() < mac_str.size()) {
        completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
        return;
      }
      completer.Reply(fit::ok(std::move(mac_str)));
      return;
    }

    if (request.write_data().size() != setup.w_length()) {
      completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
      return;
    }
    {
      std::scoped_lock lock(mutex_);
      last_control_out_index_ = setup.w_index();
    }
    completer.Reply(fit::ok(std::vector<uint8_t>{}));
  }

  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

  void handle_unknown_method(fidl::UnknownMethodMetadata<fuchsia_hardware_usb::Usb> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer) override {}

 private:
  mutable std::mutex mutex_;
  std::vector<uint8_t> descriptors_ __TA_GUARDED(mutex_);
  std::optional<std::vector<uint8_t>> mac_string_response_ __TA_GUARDED(mutex_);
  uint16_t last_control_out_index_ __TA_GUARDED(mutex_) = 0;
  std::optional<fidl::ServerBinding<fuchsia_hardware_usb::Usb>> binding_;
};

class UsbCdcEcmTest : public ::testing::Test {
 public:
  void SetUp() override {
    ASSERT_OK(loop_.StartThread("usb-cdc-ecm-parser-test"));
    loop_started_ = true;
    auto [client, server] = fidl::Endpoints<fuchsia_hardware_usb::Usb>::Create();
    client_ = std::move(client);
    sync_completion_t bound;
    ASSERT_OK(
        async::PostTask(loop_.dispatcher(), [this, server = std::move(server), &bound]() mutable {
          server_.Bind(loop_.dispatcher(), std::move(server));
          sync_completion_signal(&bound);
        }));
    ASSERT_OK(sync_completion_wait(&bound, ZX_TIME_INFINITE));
  }

  void TearDown() override {
    if (loop_started_) {
      sync_completion_t unbound;
      if (async::PostTask(loop_.dispatcher(), [this, &unbound] {
            server_.Unbind();
            sync_completion_signal(&unbound);
          }) == ZX_OK) {
        sync_completion_wait(&unbound, ZX_TIME_INFINITE);
      }
      loop_.Shutdown();
      loop_started_ = false;
    }
  }

 protected:
  void SetDescriptors(std::vector<uint8_t> descriptors) {
    server_.SetDescriptors(std::move(descriptors));
  }

  void SetMacStringResponse(std::optional<std::vector<uint8_t>> response) {
    server_.SetMacStringResponse(std::move(response));
  }

  uint16_t last_control_out_index() const { return server_.last_control_out_index(); }

  fidl::UnownedClientEnd<fuchsia_hardware_usb::Usb> usb_client() const { return client_.borrow(); }

  // Declare server_ before loop_ so loop_.Shutdown() tears down bindings before server_ is
  // destroyed.
  FakeParserUsbServer server_;
  async::Loop loop_{&kAsyncLoopConfigNoAttachToCurrentThread};
  bool loop_started_ = false;
  fidl::ClientEnd<fuchsia_hardware_usb::Usb> client_;

  // The code under test logs through the DFv2 logger, which requires a global logger instance to
  // be set. These tests do not run inside a driver host, so provide one here.
  // Suppress ERROR logs so error-path test cases don't fail Fuchsia test runner log severity
  // checks.
  fdf_testing::ScopedGlobalLogger logger_{FUCHSIA_LOG_FATAL};
};

TEST_F(UsbCdcEcmTest, ParseUsbDescriptorTest) {
  std::vector<uint8_t> buffer;
  usb_interface_info_descriptor_t test_default_ifc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = 0,
      .b_alternate_setting = 0,
      .b_num_endpoints = 0,
      .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kCdc),
      .b_interface_sub_class = 0,
      .b_interface_protocol = 0,
      .i_interface = 0,
  };
  buffer.insert(buffer.end(), reinterpret_cast<uint8_t*>(&test_default_ifc),
                reinterpret_cast<uint8_t*>(&test_default_ifc) + sizeof(test_default_ifc));
  usb_interface_info_descriptor_t test_interrupt_ifc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = 0,
      .b_alternate_setting = 0,
      .b_num_endpoints = 1,
      .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kComm),
      .b_interface_sub_class = 0,
      .b_interface_protocol = 0,
      .i_interface = 0,
  };
  buffer.insert(buffer.end(), reinterpret_cast<uint8_t*>(&test_interrupt_ifc),
                reinterpret_cast<uint8_t*>(&test_interrupt_ifc) + sizeof(test_interrupt_ifc));
  usb_cs_header_interface_descriptor_t test_cdc_header_desc = {
      .bLength = sizeof(usb_cs_header_interface_descriptor_t),
      .bDescriptorType = fidl::ToUnderlying(fdescriptor::DescriptorType::kCsInterface),
      .bDescriptorSubType = fidl::ToUnderlying(fdescriptor::CdcDescriptorSubtype::kHeader),
      .bcdCDC = 0x0110,
  };
  buffer.insert(buffer.end(), reinterpret_cast<uint8_t*>(&test_cdc_header_desc),
                reinterpret_cast<uint8_t*>(&test_cdc_header_desc) + sizeof(test_cdc_header_desc));
  usb_cs_ethernet_interface_descriptor_t test_cdc_eth_ifc = {
      .bLength = sizeof(usb_cs_ethernet_interface_descriptor_t),
      .bDescriptorType = fidl::ToUnderlying(fdescriptor::DescriptorType::kCsInterface),
      .bDescriptorSubType = fidl::ToUnderlying(fdescriptor::CdcDescriptorSubtype::kEthernet),
      .iMACAddress = 1,
      .bmEthernetStatistics = 0,
      .wMaxSegmentSize = 1,
      .wNumberMCFilters = 0,
      .bNumberPowerFilters = 0,
  };
  buffer.insert(buffer.end(), reinterpret_cast<uint8_t*>(&test_cdc_eth_ifc),
                reinterpret_cast<uint8_t*>(&test_cdc_eth_ifc) + sizeof(test_cdc_eth_ifc));
  usb_endpoint_info_descriptor_t test_int_ep = {
      .b_length = sizeof(usb_endpoint_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn),
      .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kInterrupt),
      .w_max_packet_size = 0,
      .b_interval = 0,
  };
  buffer.insert(buffer.end(), reinterpret_cast<uint8_t*>(&test_int_ep),
                reinterpret_cast<uint8_t*>(&test_int_ep) + sizeof(test_int_ep));
  usb_interface_info_descriptor_t test_data_ifc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = 0,
      .b_alternate_setting = 0,
      .b_num_endpoints = 2,
      .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kCdc),
      .b_interface_sub_class = 0,
      .b_interface_protocol = 0,
      .i_interface = 0,
  };
  buffer.insert(buffer.end(), reinterpret_cast<uint8_t*>(&test_data_ifc),
                reinterpret_cast<uint8_t*>(&test_data_ifc) + sizeof(test_data_ifc));
  usb_endpoint_info_descriptor_t test_in_ep = {
      .b_length = sizeof(usb_endpoint_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn),
      .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
      .w_max_packet_size = 0,
      .b_interval = 0,
  };
  buffer.insert(buffer.end(), reinterpret_cast<uint8_t*>(&test_in_ep),
                reinterpret_cast<uint8_t*>(&test_in_ep) + sizeof(test_in_ep));
  usb_endpoint_info_descriptor_t test_out_ep = {
      .b_length = sizeof(usb_endpoint_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = fidl::ToUnderlying(fdescriptor::EndpointDirection::kOut),
      .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
      .w_max_packet_size = 0,
      .b_interval = 0,
  };
  buffer.insert(buffer.end(), reinterpret_cast<uint8_t*>(&test_out_ep),
                reinterpret_cast<uint8_t*>(&test_out_ep) + sizeof(test_out_ep));

  SetDescriptors(std::move(buffer));
  auto parser = usb_cdc_ecm::UsbCdcDescriptorParser::Parse(usb_client());

  ASSERT_OK(parser.status_value());
}

TEST_F(UsbCdcEcmTest, ParseUsbDescriptorZeroMacIndexTest) {
  std::vector<uint8_t> buffer;
  usb_interface_info_descriptor_t test_default_ifc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = 0,
      .b_alternate_setting = 0,
      .b_num_endpoints = 0,
      .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kCdc),
      .b_interface_sub_class = 0,
      .b_interface_protocol = 0,
      .i_interface = 0,
  };
  buffer.insert(buffer.end(), reinterpret_cast<uint8_t*>(&test_default_ifc),
                reinterpret_cast<uint8_t*>(&test_default_ifc) + sizeof(test_default_ifc));
  usb_interface_info_descriptor_t test_interrupt_ifc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = 0,
      .b_alternate_setting = 0,
      .b_num_endpoints = 1,
      .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kComm),
      .b_interface_sub_class = 0,
      .b_interface_protocol = 0,
      .i_interface = 0,
  };
  buffer.insert(buffer.end(), reinterpret_cast<uint8_t*>(&test_interrupt_ifc),
                reinterpret_cast<uint8_t*>(&test_interrupt_ifc) + sizeof(test_interrupt_ifc));
  usb_cs_header_interface_descriptor_t test_cdc_header_desc = {
      .bLength = sizeof(usb_cs_header_interface_descriptor_t),
      .bDescriptorType = fidl::ToUnderlying(fdescriptor::DescriptorType::kCsInterface),
      .bDescriptorSubType = fidl::ToUnderlying(fdescriptor::CdcDescriptorSubtype::kHeader),
      .bcdCDC = 0x0110,
  };
  buffer.insert(buffer.end(), reinterpret_cast<uint8_t*>(&test_cdc_header_desc),
                reinterpret_cast<uint8_t*>(&test_cdc_header_desc) + sizeof(test_cdc_header_desc));
  usb_cs_ethernet_interface_descriptor_t test_cdc_eth_ifc = {
      .bLength = sizeof(usb_cs_ethernet_interface_descriptor_t),
      .bDescriptorType = fidl::ToUnderlying(fdescriptor::DescriptorType::kCsInterface),
      .bDescriptorSubType = fidl::ToUnderlying(fdescriptor::CdcDescriptorSubtype::kEthernet),
      .iMACAddress = 0,
      .bmEthernetStatistics = 0,
      .wMaxSegmentSize = 1,
      .wNumberMCFilters = 0,
      .bNumberPowerFilters = 0,
  };
  buffer.insert(buffer.end(), reinterpret_cast<uint8_t*>(&test_cdc_eth_ifc),
                reinterpret_cast<uint8_t*>(&test_cdc_eth_ifc) + sizeof(test_cdc_eth_ifc));
  usb_endpoint_info_descriptor_t test_int_ep = {
      .b_length = sizeof(usb_endpoint_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn),
      .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kInterrupt),
      .w_max_packet_size = 0,
      .b_interval = 0,
  };
  buffer.insert(buffer.end(), reinterpret_cast<uint8_t*>(&test_int_ep),
                reinterpret_cast<uint8_t*>(&test_int_ep) + sizeof(test_int_ep));
  usb_interface_info_descriptor_t test_data_ifc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = 0,
      .b_alternate_setting = 0,
      .b_num_endpoints = 2,
      .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kCdc),
      .b_interface_sub_class = 0,
      .b_interface_protocol = 0,
      .i_interface = 0,
  };
  buffer.insert(buffer.end(), reinterpret_cast<uint8_t*>(&test_data_ifc),
                reinterpret_cast<uint8_t*>(&test_data_ifc) + sizeof(test_data_ifc));
  usb_endpoint_info_descriptor_t test_in_ep = {
      .b_length = sizeof(usb_endpoint_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn),
      .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
      .w_max_packet_size = 0,
      .b_interval = 0,
  };
  buffer.insert(buffer.end(), reinterpret_cast<uint8_t*>(&test_in_ep),
                reinterpret_cast<uint8_t*>(&test_in_ep) + sizeof(test_in_ep));
  usb_endpoint_info_descriptor_t test_out_ep = {
      .b_length = sizeof(usb_endpoint_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = fidl::ToUnderlying(fdescriptor::EndpointDirection::kOut),
      .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
      .w_max_packet_size = 0,
      .b_interval = 0,
  };
  buffer.insert(buffer.end(), reinterpret_cast<uint8_t*>(&test_out_ep),
                reinterpret_cast<uint8_t*>(&test_out_ep) + sizeof(test_out_ep));

  SetDescriptors(std::move(buffer));
  auto parser = usb_cdc_ecm::UsbCdcDescriptorParser::Parse(usb_client());

  ASSERT_EQ(ZX_ERR_NOT_SUPPORTED, parser.status_value());
}

TEST_F(UsbCdcEcmTest, CommInterfaceIndexGreaterThanZeroTest) {
  std::vector<uint8_t> buffer;
  usb_interface_info_descriptor_t test_default_ifc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = 0,
      .b_alternate_setting = 0,
      .b_num_endpoints = 0,
      .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kCdc),
      .b_interface_sub_class = 0,
      .b_interface_protocol = 0,
      .i_interface = 0,
  };
  buffer.insert(buffer.end(), reinterpret_cast<uint8_t*>(&test_default_ifc),
                reinterpret_cast<uint8_t*>(&test_default_ifc) + sizeof(test_default_ifc));
  usb_interface_info_descriptor_t test_interrupt_ifc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = 2,
      .b_alternate_setting = 0,
      .b_num_endpoints = 1,
      .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kComm),
      .b_interface_sub_class = 0,
      .b_interface_protocol = 0,
      .i_interface = 0,
  };
  buffer.insert(buffer.end(), reinterpret_cast<uint8_t*>(&test_interrupt_ifc),
                reinterpret_cast<uint8_t*>(&test_interrupt_ifc) + sizeof(test_interrupt_ifc));
  usb_cs_header_interface_descriptor_t test_cdc_header_desc = {
      .bLength = sizeof(usb_cs_header_interface_descriptor_t),
      .bDescriptorType = fidl::ToUnderlying(fdescriptor::DescriptorType::kCsInterface),
      .bDescriptorSubType = fidl::ToUnderlying(fdescriptor::CdcDescriptorSubtype::kHeader),
      .bcdCDC = 0x0110,
  };
  buffer.insert(buffer.end(), reinterpret_cast<uint8_t*>(&test_cdc_header_desc),
                reinterpret_cast<uint8_t*>(&test_cdc_header_desc) + sizeof(test_cdc_header_desc));
  usb_cs_ethernet_interface_descriptor_t test_cdc_eth_ifc = {
      .bLength = sizeof(usb_cs_ethernet_interface_descriptor_t),
      .bDescriptorType = fidl::ToUnderlying(fdescriptor::DescriptorType::kCsInterface),
      .bDescriptorSubType = fidl::ToUnderlying(fdescriptor::CdcDescriptorSubtype::kEthernet),
      .iMACAddress = 1,
      .bmEthernetStatistics = 0,
      .wMaxSegmentSize = 1,
      .wNumberMCFilters = 0,
      .bNumberPowerFilters = 0,
  };
  buffer.insert(buffer.end(), reinterpret_cast<uint8_t*>(&test_cdc_eth_ifc),
                reinterpret_cast<uint8_t*>(&test_cdc_eth_ifc) + sizeof(test_cdc_eth_ifc));
  usb_endpoint_info_descriptor_t test_int_ep = {
      .b_length = sizeof(usb_endpoint_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn),
      .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kInterrupt),
      .w_max_packet_size = 0,
      .b_interval = 0,
  };
  buffer.insert(buffer.end(), reinterpret_cast<uint8_t*>(&test_int_ep),
                reinterpret_cast<uint8_t*>(&test_int_ep) + sizeof(test_int_ep));
  usb_interface_info_descriptor_t test_data_ifc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = 3,
      .b_alternate_setting = 0,
      .b_num_endpoints = 2,
      .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kCdc),
      .b_interface_sub_class = 0,
      .b_interface_protocol = 0,
      .i_interface = 0,
  };
  buffer.insert(buffer.end(), reinterpret_cast<uint8_t*>(&test_data_ifc),
                reinterpret_cast<uint8_t*>(&test_data_ifc) + sizeof(test_data_ifc));
  usb_endpoint_info_descriptor_t test_in_ep = {
      .b_length = sizeof(usb_endpoint_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn),
      .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
      .w_max_packet_size = 0,
      .b_interval = 0,
  };
  buffer.insert(buffer.end(), reinterpret_cast<uint8_t*>(&test_in_ep),
                reinterpret_cast<uint8_t*>(&test_in_ep) + sizeof(test_in_ep));
  usb_endpoint_info_descriptor_t test_out_ep = {
      .b_length = sizeof(usb_endpoint_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = fidl::ToUnderlying(fdescriptor::EndpointDirection::kOut),
      .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
      .w_max_packet_size = 0,
      .b_interval = 0,
  };
  buffer.insert(buffer.end(), reinterpret_cast<uint8_t*>(&test_out_ep),
                reinterpret_cast<uint8_t*>(&test_out_ep) + sizeof(test_out_ep));

  SetDescriptors(std::move(buffer));
  auto parser = usb_cdc_ecm::UsbCdcDescriptorParser::Parse(usb_client());

  ASSERT_OK(parser.status_value());
  EXPECT_EQ(parser->GetCommInterface().number, 2);

  const fdescriptor::wire::UsbSetup setup = {
      .bm_request_type = kClassInterfaceOut,
      .b_request = 0,
      .w_value = 0,
      .w_index = parser->GetCommInterface().number,
      .w_length = 0,
  };
  const fidl::WireResult result =
      fidl::WireCall(usb_client())->ControlTransfer(setup, /*timeout_ns=*/0, {});
  ASSERT_OK(result.status());
  ASSERT_TRUE(result->is_ok());
  EXPECT_EQ(last_control_out_index(), 2);
}

TEST_F(UsbCdcEcmTest, ParseUsbDescriptorOversizedMacStringTest) {
  std::vector<uint8_t> buffer;
  auto append = [&buffer](const auto& desc) {
    const auto* bytes = reinterpret_cast<const uint8_t*>(&desc);
    buffer.insert(buffer.end(), bytes, bytes + sizeof(desc));
  };
  append(usb_interface_info_descriptor_t{
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = 0,
      .b_alternate_setting = 0,
      .b_num_endpoints = 0,
      .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kCdc),
  });
  append(usb_interface_info_descriptor_t{
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = 0,
      .b_alternate_setting = 0,
      .b_num_endpoints = 1,
      .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kComm),
  });
  append(usb_cs_header_interface_descriptor_t{
      .bLength = sizeof(usb_cs_header_interface_descriptor_t),
      .bDescriptorType = fidl::ToUnderlying(fdescriptor::DescriptorType::kCsInterface),
      .bDescriptorSubType = fidl::ToUnderlying(fdescriptor::CdcDescriptorSubtype::kHeader),
      .bcdCDC = 0x0110,
  });
  append(usb_cs_ethernet_interface_descriptor_t{
      .bLength = sizeof(usb_cs_ethernet_interface_descriptor_t),
      .bDescriptorType = fidl::ToUnderlying(fdescriptor::DescriptorType::kCsInterface),
      .bDescriptorSubType = fidl::ToUnderlying(fdescriptor::CdcDescriptorSubtype::kEthernet),
      .iMACAddress = 1,
      .wMaxSegmentSize = 1500,
  });
  append(usb_endpoint_info_descriptor_t{
      .b_length = sizeof(usb_endpoint_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn),
      .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kInterrupt),
  });
  append(usb_interface_info_descriptor_t{
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = 0,
      .b_alternate_setting = 0,
      .b_num_endpoints = 2,
      .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kCdc),
  });
  append(usb_endpoint_info_descriptor_t{
      .b_length = sizeof(usb_endpoint_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn),
      .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
  });
  append(usb_endpoint_info_descriptor_t{
      .b_length = sizeof(usb_endpoint_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = fidl::ToUnderlying(fdescriptor::EndpointDirection::kOut),
      .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
  });

  std::vector<uint8_t> oversized = BuildDefaultMacStringDescriptor();
  oversized.push_back(0);
  oversized.push_back(0);
  SetMacStringResponse(std::move(oversized));
  SetDescriptors(std::move(buffer));

  auto parser = usb_cdc_ecm::UsbCdcDescriptorParser::Parse(usb_client());
  EXPECT_STATUS(parser.status_value(), ZX_ERR_IO);
}

constexpr uint8_t kTestIntEpAddr = fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn) | 0x01;
constexpr uint8_t kTestRxEpAddr = fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn) | 0x02;
constexpr uint8_t kTestTxEpAddr = fidl::ToUnderlying(fdescriptor::EndpointDirection::kOut) | 0x03;
constexpr uint16_t kTestMtu = 32768;
constexpr uint16_t kTestIntMaxPacketSize = 64;

std::vector<uint8_t> BuildCommDescriptors(uint16_t mtu = kTestMtu,
                                          uint16_t int_max_packet_size = kTestIntMaxPacketSize) {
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

std::vector<uint8_t> BuildValidCdcEcmDescriptors(
    uint16_t mtu = kTestMtu, uint16_t int_max_packet_size = kTestIntMaxPacketSize) {
  std::vector<uint8_t> buffer = BuildCommDescriptors(mtu, int_max_packet_size);
  std::vector<uint8_t> data = BuildDataDescriptors();
  buffer.insert(buffer.end(), data.begin(), data.end());
  return buffer;
}

template <typename T>
std::vector<uint8_t> ToBytes(const T& value) {
  const auto* ptr = reinterpret_cast<const uint8_t*>(&value);
  return std::vector<uint8_t>(ptr, ptr + sizeof(value));
}

struct CompletionSpec {
  zx_status_t status = ZX_OK;
  std::vector<uint8_t> data;
  std::optional<size_t> actual_override;

  static CompletionSpec Status(zx_status_t status, size_t actual = 0) {
    return CompletionSpec{.status = status, .data = {}, .actual_override = actual};
  }

  static CompletionSpec Data(zx_status_t status, std::vector<uint8_t> data,
                             std::optional<size_t> actual_override = std::nullopt) {
    return CompletionSpec{
        .status = status,
        .data = std::move(data),
        .actual_override = actual_override,
    };
  }
};

// Thread-safe FIDL Endpoint server fake with VMO tracking, batched completions, malformed
// completion injection, disconnect simulation, and zero-sleep wakeup notifications.
class FakeCdcEndpoint : public fidl::Server<fendpoint::Endpoint> {
 public:
  FakeCdcEndpoint(uint8_t ep_addr, fit::function<void()> notify_wakeup)
      : ep_addr_(ep_addr), notify_wakeup_(std::move(notify_wakeup)) {}

  void Connect(async_dispatcher_t* dispatcher, fidl::ServerEnd<fendpoint::Endpoint> server) {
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

  void Disconnect(zx_status_t epitaph = ZX_ERR_CANCELED) {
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

  // fuchsia_hardware_usb_endpoint::Endpoint implementation.
  void GetInfo(GetInfoCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }

  void GetAlignmentInfo(GetAlignmentInfoCompleter::Sync& completer) override {
    completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
  }

  void RegisterVmos(RegisterVmosRequest& request, RegisterVmosCompleter::Sync& completer) override {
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

  void UnregisterVmos(UnregisterVmosRequest& request,
                      UnregisterVmosCompleter::Sync& completer) override {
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

  void QueueRequests(QueueRequestsRequest& request,
                     QueueRequestsCompleter::Sync& completer) override {
    std::vector<fendpoint::Completion> auto_completions;
    {
      std::scoped_lock lock(mutex_);
      total_queued_count_ += request.req().size();
      if (auto_complete_status_.has_value()) {
        const zx_status_t auto_status = *auto_complete_status_;
        auto_completions.reserve(request.req().size());
        for (auto& req : request.req()) {
          auto_completions.push_back(std::move(fendpoint::Completion()
                                                   .request(std::move(req))
                                                   .status(auto_status)
                                                   .transfer_size(0)));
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

  void CancelAll(CancelAllCompleter::Sync& completer) override {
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

  uint8_t ep_addr() const { return ep_addr_; }

  size_t QueuedCount() const {
    std::scoped_lock lock(mutex_);
    return requests_.size();
  }

  size_t TotalQueuedCount() const {
    std::scoped_lock lock(mutex_);
    return total_queued_count_;
  }

  size_t CancelAllCount() const {
    std::scoped_lock lock(mutex_);
    return cancel_all_count_;
  }

  size_t UnbindCount() const {
    std::scoped_lock lock(mutex_);
    return unbind_count_;
  }

  size_t AutoCompleteCount() const {
    std::scoped_lock lock(mutex_);
    return auto_complete_count_;
  }

  void ResetAutoCompleteCount() {
    std::scoped_lock lock(mutex_);
    auto_complete_count_ = 0;
  }

  void SetAutoCompleteStatus(std::optional<zx_status_t> status) {
    std::scoped_lock lock(mutex_);
    auto_complete_status_ = status;
  }

  void SetRegisterVmoLimit(std::optional<size_t> limit) {
    std::scoped_lock lock(mutex_);
    register_vmo_limit_ = limit;
  }

  void SetCancelAllStatus(zx_status_t status) {
    std::scoped_lock lock(mutex_);
    cancel_all_status_ = status;
  }

  void SetOnCancelAll(std::function<void(FakeCdcEndpoint&)> cb) {
    std::scoped_lock lock(mutex_);
    on_cancel_all_ = std::move(cb);
  }

  std::optional<bool> FrontShort() const {
    std::scoped_lock lock(mutex_);
    if (requests_.empty()) {
      return std::nullopt;
    }
    return requests_.front().short_().value_or(false);
  }

  zx::result<std::vector<uint8_t>> ReadFrontData() const {
    std::scoped_lock lock(mutex_);
    if (requests_.empty()) {
      return zx::error(ZX_ERR_BAD_STATE);
    }
    return ReadRequestDataLocked(requests_.front());
  }

  zx::result<std::vector<std::vector<uint8_t>>> ReadAllQueuedData() const {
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

  bool CompleteNext(zx_status_t status, size_t actual = 0) {
    return CompleteBatch({CompletionSpec::Status(status, actual)});
  }

  bool CompleteNext(zx_status_t status, std::vector<uint8_t> data,
                    std::optional<size_t> actual_override = std::nullopt) {
    return CompleteBatch({CompletionSpec::Data(status, std::move(data), actual_override)});
  }

  bool CompleteBatch(const std::vector<CompletionSpec>& specs) {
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

  bool SendRawCompletions(std::vector<fendpoint::Completion> completions) {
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

 private:
  struct RegisteredVmo {
    zx::vmo vmo;
    size_t size = 0;
  };

  zx::result<std::vector<uint8_t>> ReadRequestDataLocked(const frequest::Request& req) const
      __TA_REQUIRES(mutex_) {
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

  void OnUnbound(uint64_t gen) {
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

  fendpoint::Completion BuildCompletionLocked(frequest::Request req, const CompletionSpec& spec)
      __TA_REQUIRES(mutex_) {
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

  static void SendCompletionsChunked(const fidl::ServerBinding<fendpoint::Endpoint>& binding,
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

  const uint8_t ep_addr_;
  fit::function<void()> notify_wakeup_;

  mutable std::mutex mutex_;
  bool connected_ __TA_GUARDED(mutex_) = false;
  uint64_t binding_gen_ __TA_GUARDED(mutex_) = 0;
  size_t connect_count_ __TA_GUARDED(mutex_) = 0;
  size_t unbind_count_ __TA_GUARDED(mutex_) = 0;
  std::unordered_map<uint64_t, RegisteredVmo> vmos_ __TA_GUARDED(mutex_);
  std::deque<frequest::Request> requests_ __TA_GUARDED(mutex_);
  size_t total_queued_count_ __TA_GUARDED(mutex_) = 0;
  size_t cancel_all_count_ __TA_GUARDED(mutex_) = 0;
  size_t auto_complete_count_ __TA_GUARDED(mutex_) = 0;
  std::optional<zx_status_t> auto_complete_status_ __TA_GUARDED(mutex_);
  std::optional<size_t> register_vmo_limit_ __TA_GUARDED(mutex_);
  zx_status_t cancel_all_status_ __TA_GUARDED(mutex_) = ZX_OK;
  std::function<void(FakeCdcEndpoint&)> on_cancel_all_ __TA_GUARDED(mutex_);
  // Declare ServerBinding last so its destructor synchronously tears down the binding on the
  // environment dispatcher (discarding the close handler) before FakeCdcEndpoint state is
  // destroyed.
  std::optional<fidl::ServerBinding<fendpoint::Endpoint>> binding_;
};

class FakeUsbFidlServer : public fidl::testing::TestBase<fuchsia_hardware_usb::Usb> {
 public:
  FakeUsbFidlServer() : descriptors_(BuildValidCdcEcmDescriptors()) {}

  void SetDispatcher(async_dispatcher_t* dispatcher) {
    std::scoped_lock lock(mutex_);
    dispatcher_ = dispatcher;
  }

  fidl::ProtocolHandler<fuchsia_hardware_usb::Usb> CreateHandler(async_dispatcher_t* dispatcher) {
    SetDispatcher(dispatcher);
    return bindings_.CreateHandler(this, dispatcher, fidl::kIgnoreBindingClosure);
  }

  void CloseBindings() { bindings_.CloseAll(ZX_ERR_PEER_CLOSED); }

  void SetWakeupDispatcher(async_dispatcher_t* dispatcher) {
    std::scoped_lock lock(wakeup_mutex_);
    wakeup_dispatcher_ = dispatcher;
  }

  void NotifyWakeup() {
    std::scoped_lock lock(wakeup_mutex_);
    if (wakeup_dispatcher_ != nullptr) {
      async::PostTask(wakeup_dispatcher_, [] {});
    }
  }

  FakeCdcEndpoint& Endpoint(uint8_t ep_addr) {
    std::scoped_lock lock(mutex_);
    return EndpointLocked(ep_addr);
  }

  void SetConnectError(uint8_t ep_addr, zx_status_t status) {
    std::scoped_lock lock(mutex_);
    if (status == ZX_OK) {
      connect_errors_.erase(ep_addr);
    } else {
      connect_errors_[ep_addr] = status;
    }
  }

  std::vector<uint8_t> ConnectedEndpoints() const {
    std::scoped_lock lock(mutex_);
    return connected_endpoints_;
  }

  size_t ResetEndpointCount(uint8_t ep_addr) const {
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

  uint16_t last_packet_filter() const {
    std::scoped_lock lock(mutex_);
    return last_packet_filter_;
  }

  size_t control_out_count() const {
    std::scoped_lock lock(mutex_);
    return control_out_count_;
  }

  size_t set_interface_count() const {
    std::scoped_lock lock(mutex_);
    return set_interface_count_;
  }

  void set_control_out_status(zx_status_t status) {
    std::scoped_lock lock(mutex_);
    control_out_status_ = status;
    control_out_statuses_.clear();
  }

  // Queues per-call ControlOut() statuses consumed in FIFO order; once empty,
  // ControlOut() falls back to control_out_status_.
  void set_control_out_statuses(std::initializer_list<zx_status_t> statuses) {
    std::scoped_lock lock(mutex_);
    control_out_statuses_.assign(statuses.begin(), statuses.end());
  }

  // When set, invoked outside mutex_ for each OUT ControlTransfer(); the hook must invoke the
  // provided finish callback to complete the FIDL reply.
  void set_on_control_out(std::function<void(uint8_t, uint16_t, fit::callback<void()>)> cb) {
    std::scoped_lock lock(mutex_);
    on_control_out_ = std::move(cb);
  }

  void set_reset_endpoint_status(zx_status_t status) {
    std::scoped_lock lock(mutex_);
    reset_endpoint_status_ = status;
  }

  void set_on_reset_endpoint(std::function<void(uint8_t)> cb) {
    std::scoped_lock lock(mutex_);
    on_reset_endpoint_ = std::move(cb);
  }

  void set_descriptors(std::vector<uint8_t> descriptors) {
    std::scoped_lock lock(mutex_);
    descriptors_ = std::move(descriptors);
  }

  void set_get_descriptors_status(zx_status_t status) {
    std::scoped_lock lock(mutex_);
    get_descriptors_status_ = status;
  }

  void AppendDescriptors(std::span<const uint8_t> bytes) {
    std::scoped_lock lock(mutex_);
    descriptors_.insert(descriptors_.end(), bytes.begin(), bytes.end());
  }

  // fuchsia_hardware_usb::Usb implementation.
  void GetDescriptors(GetDescriptorsCompleter::Sync& completer) override {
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

  void ControlTransfer(ControlTransferRequest& request,
                       ControlTransferCompleter::Sync& completer) override {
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
                   completer = completer.ToAsync()]() mutable {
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

  void SetInterface(SetInterfaceRequest& request, SetInterfaceCompleter::Sync& completer) override {
    {
      std::scoped_lock lock(mutex_);
      set_interface_count_++;
    }
    completer.Reply(fit::ok());
    NotifyWakeup();
  }

  void ResetEndpoint(ResetEndpointRequest& request,
                     ResetEndpointCompleter::Sync& completer) override {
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

  void ConnectToEndpoint(ConnectToEndpointRequest& request,
                         ConnectToEndpointCompleter::Sync& completer) override {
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

  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

  void handle_unknown_method(fidl::UnknownMethodMetadata<fuchsia_hardware_usb::Usb> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer) override {}

 private:
  FakeCdcEndpoint& EndpointLocked(uint8_t ep_addr) __TA_REQUIRES(mutex_) {
    auto [it, inserted] = endpoints_.try_emplace(ep_addr, nullptr);
    if (inserted) {
      it->second = std::make_unique<FakeCdcEndpoint>(ep_addr, [this] { NotifyWakeup(); });
    }
    return *it->second;
  }

  mutable std::mutex mutex_;
  async_dispatcher_t* dispatcher_ __TA_GUARDED(mutex_) = nullptr;
  std::vector<uint8_t> descriptors_ __TA_GUARDED(mutex_);
  zx_status_t get_descriptors_status_ __TA_GUARDED(mutex_) = ZX_OK;
  std::map<uint8_t, std::unique_ptr<FakeCdcEndpoint>> endpoints_ __TA_GUARDED(mutex_);
  std::map<uint8_t, zx_status_t> connect_errors_ __TA_GUARDED(mutex_);
  std::vector<uint8_t> connected_endpoints_ __TA_GUARDED(mutex_);
  size_t int_reset_count_ __TA_GUARDED(mutex_) = 0;
  size_t rx_reset_count_ __TA_GUARDED(mutex_) = 0;
  size_t tx_reset_count_ __TA_GUARDED(mutex_) = 0;
  uint16_t last_packet_filter_ __TA_GUARDED(mutex_) = 0;
  size_t control_out_count_ __TA_GUARDED(mutex_) = 0;
  size_t set_interface_count_ __TA_GUARDED(mutex_) = 0;
  zx_status_t control_out_status_ __TA_GUARDED(mutex_) = ZX_OK;
  std::deque<zx_status_t> control_out_statuses_ __TA_GUARDED(mutex_);
  zx_status_t reset_endpoint_status_ __TA_GUARDED(mutex_) = ZX_OK;
  std::function<void(uint8_t)> on_reset_endpoint_ __TA_GUARDED(mutex_);
  std::function<void(uint8_t, uint16_t, fit::callback<void()>)> on_control_out_
      __TA_GUARDED(mutex_);

  std::mutex wakeup_mutex_;
  async_dispatcher_t* wakeup_dispatcher_ __TA_GUARDED(wakeup_mutex_) = nullptr;

  fidl::ServerBindingGroup<fuchsia_hardware_usb::Usb> bindings_;
};

// Banjo USB composite parent fake for claiming additional interfaces when no IAD is present.
class FakeUsbCompositeServer {
 public:
  explicit FakeUsbCompositeServer(fit::function<void(std::span<const uint8_t>)> on_claim_interface)
      : on_claim_interface_(std::move(on_claim_interface)) {
    composite_ops_.get_additional_descriptor_length = CompositeGetAdditionalDescriptorLength;
    composite_ops_.get_additional_descriptor_list = CompositeGetAdditionalDescriptorList;
    composite_ops_.claim_interface = CompositeClaimInterface;
  }

  compat::DeviceServer::BanjoConfig GetBanjoConfig() {
    compat::DeviceServer::BanjoConfig config{ZX_PROTOCOL_USB_COMPOSITE};
    config.callbacks[ZX_PROTOCOL_USB_COMPOSITE] = composite_banjo_server_.callback();
    return config;
  }

  size_t claimed_interface_count() const {
    fbl::AutoLock lock(&mutex_);
    return claimed_interface_count_;
  }

  void set_additional_descriptors(std::vector<uint8_t> additional_descriptors) {
    fbl::AutoLock lock(&mutex_);
    additional_descriptors_ = std::move(additional_descriptors);
  }

 private:
  static size_t CompositeGetAdditionalDescriptorLength(void* ctx) {
    auto* self = static_cast<FakeUsbCompositeServer*>(ctx);
    fbl::AutoLock lock(&self->mutex_);
    return self->additional_descriptors_.size();
  }

  static zx_status_t CompositeGetAdditionalDescriptorList(void* ctx, uint8_t* out_descs_buffer,
                                                          size_t descs_size,
                                                          size_t* out_descs_actual) {
    auto* self = static_cast<FakeUsbCompositeServer*>(ctx);
    fbl::AutoLock lock(&self->mutex_);
    if (descs_size < self->additional_descriptors_.size()) {
      return ZX_ERR_BUFFER_TOO_SMALL;
    }
    size_t len = self->additional_descriptors_.size();
    if (len > 0) {
      memcpy(out_descs_buffer, self->additional_descriptors_.data(), len);
    }
    *out_descs_actual = len;
    return ZX_OK;
  }

  static zx_status_t CompositeClaimInterface(void* ctx, const usb_interface_descriptor_t* desc,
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

  mutable fbl::Mutex mutex_;
  fit::function<void(std::span<const uint8_t>)> on_claim_interface_;
  std::vector<uint8_t> additional_descriptors_ __TA_GUARDED(mutex_);
  size_t claimed_interface_count_ __TA_GUARDED(mutex_) = 0;
  usb_composite_protocol_ops_t composite_ops_{};
  compat::BanjoServer composite_banjo_server_{ZX_PROTOCOL_USB_COMPOSITE, this, &composite_ops_};
};

class UsbCdcEcmTestEnvironment : public fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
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

  FakeUsbCompositeServer& composite_server() { return composite_server_; }
  FakeUsbFidlServer& usb_fidl_server() { return usb_fidl_server_; }

 private:
  // Declare usb_fidl_server_ before composite_server_ and device_server_ last so device_server_
  // tears down first and composite_server_'s claim callback never dangles.
  FakeUsbFidlServer usb_fidl_server_;
  FakeUsbCompositeServer composite_server_{
      [this](std::span<const uint8_t> bytes) { usb_fidl_server_.AppendDescriptors(bytes); }};
  compat::DeviceServer device_server_;
};

class UsbCdcEcmFixtureConfig final {
 public:
  using DriverType = usb_cdc_ecm::UsbCdcEcm;
  using EnvironmentType = UsbCdcEcmTestEnvironment;
};

using DriverTest = fdf_testing::ForegroundDriverTest<UsbCdcEcmFixtureConfig>;

// Event-driven wait on the foreground dispatcher until |condition| is satisfied, with zero polling
// timers, sleeps, or arbitrary timeouts. State changes on the background fake USB FIDL server post
// a no-op wakeup task onto the foreground dispatcher so RunUntil(..., infinite()) re-evaluates
// |condition| immediately without lost wakeups.
template <typename Condition>
void RunUntilEvent(DriverTest& driver_test, Condition&& condition) {
  async_dispatcher_t* fg_dispatcher =
      driver_test.runtime().GetForegroundDispatcher()->async_dispatcher();
  FakeUsbFidlServer* fidl_server = nullptr;
  driver_test.RunInEnvironmentTypeContext(
      [&](UsbCdcEcmTestEnvironment& env) { fidl_server = &env.usb_fidl_server(); });
  fidl_server->SetWakeupDispatcher(fg_dispatcher);
  auto clear_wakeup = fit::defer([&] { fidl_server->SetWakeupDispatcher(nullptr); });
  driver_test.runtime().RunUntil(std::forward<Condition>(condition), zx::duration::infinite());
}

// Drains all pending foreground events and runs a synchronization barrier through the background
// environment dispatcher.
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

size_t GetCancelAllCount(DriverTest& driver_test, uint8_t ep_addr) {
  size_t count = 0;
  driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    count = env.usb_fidl_server().Endpoint(ep_addr).CancelAllCount();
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

size_t GetAutoCompleteCount(DriverTest& driver_test, uint8_t ep_addr) {
  size_t count = 0;
  driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    count = env.usb_fidl_server().Endpoint(ep_addr).AutoCompleteCount();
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

// Callers must wrap in ASSERT_NO_FATAL_FAILURE.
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

struct RecordedEthernetIfcState {
  std::vector<uint32_t> status_history;
  std::vector<std::vector<uint8_t>> received_frames;
};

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

void RecordTxStatusCallback(void* cookie, zx_status_t status, ethernet_netbuf_t* netbuf) {
  *static_cast<std::optional<zx_status_t>*>(cookie) = status;
}

struct TestTxFrame {
  std::vector<uint8_t> storage;
  std::optional<zx_status_t> status;
};

// Callers must wrap in ASSERT_NO_FATAL_FAILURE.
void StartNoOpEthernet(usb_cdc_ecm::UsbCdcEcm* drv, ethernet_info_t* info_out) {
  ASSERT_OK(drv->EthernetImplQuery(0, info_out));
  ASSERT_GE(info_out->netbuf_size, sizeof(ethernet_netbuf_t));
  ethernet_ifc_protocol_t ifc = NoOpEthernetIfc();
  ASSERT_OK(drv->EthernetImplStart(&ifc));
}

void QueueTestTxFrame(usb_cdc_ecm::UsbCdcEcm* drv, size_t netbuf_size, TestTxFrame* frame,
                      const uint8_t* data, size_t len,
                      ethernet_impl_queue_tx_callback cb = RecordTxStatusCallback,
                      void* cookie = nullptr) {
  EXPECT_GE(netbuf_size, sizeof(ethernet_netbuf_t));
  if (netbuf_size < sizeof(ethernet_netbuf_t)) {
    return;
  }
  frame->status.reset();
  frame->storage.assign(netbuf_size, 0);
  auto* netbuf = reinterpret_cast<ethernet_netbuf_t*>(frame->storage.data());
  netbuf->data_buffer = data;
  netbuf->data_size = len;
  drv->EthernetImplQueueTx(0, netbuf, cb, cookie != nullptr ? cookie : &frame->status);
}

class UsbCdcEcmDriverTest : public ::testing::Test {
 public:
  void SetUp() override {
    ASSERT_OK(driver_test_.StartDriver().status_value());
    driver_started_ = true;
    // Wait for Start()'s initial interrupt request to arrive on the FIDL endpoint server.
    RunUntilEvent(driver_test_, [&] { return QueuedCount(kTestIntEpAddr) == 1u; });
  }

  void TearDown() override {
    SetOnControlOut(nullptr);
    SetControlOutStatus(ZX_OK);
    if (driver_started_) {
      ASSERT_OK(driver_test_.StopDriver().status_value());
      driver_started_ = false;
    }
  }

  DriverTest& driver_test() { return driver_test_; }

  size_t QueuedCount(uint8_t ep_addr) { return GetQueuedCount(driver_test_, ep_addr); }

  size_t TotalQueuedCount(uint8_t ep_addr) { return GetTotalQueuedCount(driver_test_, ep_addr); }

  size_t CancelAllCount(uint8_t ep_addr) { return GetCancelAllCount(driver_test_, ep_addr); }

  size_t AutoCompleteCount(uint8_t ep_addr) { return GetAutoCompleteCount(driver_test_, ep_addr); }

  size_t ResetEndpointCount(uint8_t ep_addr) {
    return GetResetEndpointCount(driver_test_, ep_addr);
  }

  uint16_t LastPacketFilter() {
    uint16_t filter = 0;
    driver_test_.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      filter = env.usb_fidl_server().last_packet_filter();
    });
    return filter;
  }

  void SetControlOutStatus(zx_status_t status) {
    driver_test_.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      env.usb_fidl_server().set_control_out_status(status);
    });
  }

  void SetControlOutStatuses(std::initializer_list<zx_status_t> statuses) {
    driver_test_.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      env.usb_fidl_server().set_control_out_statuses(statuses);
    });
  }

  void SetOnControlOut(std::function<void(uint8_t, uint16_t, fit::callback<void()>)> cb) {
    driver_test_.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      env.usb_fidl_server().set_on_control_out(std::move(cb));
    });
  }

  void SetResetEndpointStatus(zx_status_t status) {
    driver_test_.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      env.usb_fidl_server().set_reset_endpoint_status(status);
    });
  }

  void SetAutoCompleteStatus(uint8_t ep_addr, std::optional<zx_status_t> status) {
    driver_test_.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      env.usb_fidl_server().Endpoint(ep_addr).SetAutoCompleteStatus(status);
    });
  }

  void ResetAutoCompleteCount(uint8_t ep_addr) {
    driver_test_.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      env.usb_fidl_server().Endpoint(ep_addr).ResetAutoCompleteCount();
    });
  }

  bool CompleteNext(uint8_t ep_addr, zx_status_t status, size_t actual = 0) {
    bool ok = false;
    driver_test_.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      ok = env.usb_fidl_server().Endpoint(ep_addr).CompleteNext(status, actual);
    });
    return ok;
  }

  bool CompleteNext(uint8_t ep_addr, zx_status_t status, std::vector<uint8_t> data,
                    std::optional<size_t> actual_override = std::nullopt) {
    bool ok = false;
    driver_test_.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      ok = env.usb_fidl_server().Endpoint(ep_addr).CompleteNext(status, std::move(data),
                                                                actual_override);
    });
    return ok;
  }

  bool CompleteBatch(uint8_t ep_addr, const std::vector<CompletionSpec>& specs) {
    bool ok = false;
    driver_test_.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      ok = env.usb_fidl_server().Endpoint(ep_addr).CompleteBatch(specs);
    });
    return ok;
  }

  bool SendRawCompletions(uint8_t ep_addr, std::vector<fendpoint::Completion> completions) {
    bool ok = false;
    driver_test_.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      ok = env.usb_fidl_server().Endpoint(ep_addr).SendRawCompletions(std::move(completions));
    });
    return ok;
  }

  zx::result<std::vector<uint8_t>> ReadFrontData(uint8_t ep_addr) {
    zx::result<std::vector<uint8_t>> res = zx::error(ZX_ERR_BAD_STATE);
    driver_test_.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      res = env.usb_fidl_server().Endpoint(ep_addr).ReadFrontData();
    });
    return res;
  }

  // Callers must wrap in ASSERT_NO_FATAL_FAILURE.
  void SendNetworkConnection(bool online) {
    SendNetworkConnectionNotification(driver_test_, online);
  }

 protected:
  bool driver_started_ = false;

 private:
  DriverTest driver_test_;
};

TEST_F(UsbCdcEcmDriverTest, InterruptHandlingAndStopCancellation) {
  ASSERT_EQ(QueuedCount(kTestIntEpAddr), 1u);

  // Deliver a CONNECTION_SPEED_CHANGE interrupt notification and verify both upstream and
  // downstream speeds are updated independently.
  {
    const size_t prev_total = TotalQueuedCount(kTestIntEpAddr);
    usb_cdc_speed_change_notification_t packet = {
        .notification = {
            .bmRequestType = kClassInterfaceIn,
            .bNotification =
                fidl::ToUnderlying(fdescriptor::CdcNotification::kConnectionSpeedChange),
            .wValue = 0,
            .wIndex = 0,
            .wLength = 8,
        },
        .downlink_br = 987'654'321u,
        .uplink_br = 123'456'789u,
    };
    ASSERT_TRUE(CompleteNext(kTestIntEpAddr, ZX_OK, ToBytes(packet)));
    RunUntilEvent(driver_test(),
                  [&] { return TotalQueuedCount(kTestIntEpAddr) == prev_total + 1; });
  }

  EXPECT_EQ(driver_test().driver()->us_bps(), 123'456'789u);
  EXPECT_EQ(driver_test().driver()->ds_bps(), 987'654'321u);
  ASSERT_EQ(QueuedCount(kTestIntEpAddr), 1u);

  // Deliver a NETWORK_CONNECTION (online) notification to queue all kMaxRxRequests (64) RX
  // requests over FIDL.
  ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(true));
  RunUntilEvent(driver_test(), [&] {
    return QueuedCount(kTestRxEpAddr) == usb_cdc_ecm::UsbCdcEcm::kMaxRxRequests;
  });

  constexpr size_t kInitialRxQueued = usb_cdc_ecm::UsbCdcEcm::kMaxRxRequests;
  ASSERT_EQ(QueuedCount(kTestRxEpAddr), kInitialRxQueued);
  ASSERT_EQ(QueuedCount(kTestIntEpAddr), 1u);

  // Completing an RX request with ZX_ERR_CANCELED must return it to the pool without requeueing.
  {
    const size_t prev_rx_total = TotalQueuedCount(kTestRxEpAddr);
    ASSERT_TRUE(CompleteNext(kTestRxEpAddr, ZX_ERR_CANCELED));
    FlushDriverAndEnv(driver_test());
    EXPECT_EQ(TotalQueuedCount(kTestRxEpAddr), prev_rx_total);
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), kInitialRxQueued - 1);
  }

  // Completing another RX request with ZX_OK while the endpoint auto-completes requeues with
  // ZX_ERR_IO_NOT_PRESENT must re-arm the previously parked buffer + the completed one (2 total),
  // then park both cleanly without deadlocking or re-queuing.
  {
    ResetAutoCompleteCount(kTestRxEpAddr);
    SetAutoCompleteStatus(kTestRxEpAddr, ZX_ERR_IO_NOT_PRESENT);
    ASSERT_TRUE(CompleteNext(kTestRxEpAddr, ZX_OK));
    RunUntilEvent(driver_test(), [&] { return AutoCompleteCount(kTestRxEpAddr) == 2u; });
    SetAutoCompleteStatus(kTestRxEpAddr, std::nullopt);
    FlushDriverAndEnv(driver_test());
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), kInitialRxQueued - 2);
  }

  // StopDriver() must call FIDL CancelAll on all three endpoints and never use legacy Banjo
  // data-path ops.
  ASSERT_OK(driver_test().StopDriver().status_value());
  driver_started_ = false;
  FlushDriverAndEnv(driver_test());

  EXPECT_EQ(CancelAllCount(kTestIntEpAddr), 1u);
  EXPECT_EQ(CancelAllCount(kTestTxEpAddr), 1u);
  EXPECT_EQ(CancelAllCount(kTestRxEpAddr), 1u);
  EXPECT_EQ(QueuedCount(kTestIntEpAddr), 0u);
  EXPECT_EQ(QueuedCount(kTestRxEpAddr), 0u);
  EXPECT_EQ(QueuedCount(kTestTxEpAddr), 0u);
}

TEST_F(UsbCdcEcmDriverTest, QueueTxAndStopDrainsPendingTxQueue) {
  usb_cdc_ecm::UsbCdcEcm* drv = driver_test().driver();

  ethernet_info_t info = {};
  ASSERT_OK(drv->EthernetImplQuery(0, &info));
  ASSERT_GE(info.netbuf_size, sizeof(ethernet_netbuf_t));

  const std::vector<uint8_t> payload = {1, 2, 3, 4, 5, 6, 7, 8};
  auto make_netbuf = [&](std::vector<uint8_t>& storage, const uint8_t* data,
                         size_t len) -> ethernet_netbuf_t* {
    storage.assign(info.netbuf_size, 0);
    auto* netbuf = reinterpret_cast<ethernet_netbuf_t*>(storage.data());
    netbuf->data_buffer = data;
    netbuf->data_size = len;
    return netbuf;
  };
  auto tx_cb = [](void* cookie, zx_status_t status, ethernet_netbuf_t* netbuf) {
    *static_cast<std::optional<zx_status_t>*>(cookie) = status;
  };

  // QueueTx before EthernetImplStart must fail with ZX_ERR_BAD_STATE.
  {
    std::vector<uint8_t> buf;
    std::optional<zx_status_t> tx_status;
    drv->EthernetImplQueueTx(0, make_netbuf(buf, payload.data(), payload.size()), tx_cb,
                             &tx_status);
    ASSERT_TRUE(tx_status.has_value());
    EXPECT_STATUS(tx_status.value(), ZX_ERR_BAD_STATE);
  }

  ethernet_ifc_protocol_t ifc = NoOpEthernetIfc();
  ASSERT_OK(drv->EthernetImplStart(&ifc));

  // Invalid frame lengths (0 and > MTU) and null data_buffer must fail immediately with
  // ZX_ERR_INVALID_ARGS.
  for (size_t invalid_len : {size_t{0}, static_cast<size_t>(kTestMtu) + 1}) {
    std::vector<uint8_t> buf;
    std::optional<zx_status_t> status_out;
    drv->EthernetImplQueueTx(0, make_netbuf(buf, payload.data(), invalid_len), tx_cb, &status_out);
    ASSERT_TRUE(status_out.has_value());
    EXPECT_STATUS(status_out.value(), ZX_ERR_INVALID_ARGS);
  }
  {
    std::vector<uint8_t> buf;
    std::optional<zx_status_t> status_out;
    drv->EthernetImplQueueTx(0, make_netbuf(buf, nullptr, payload.size()), tx_cb, &status_out);
    ASSERT_TRUE(status_out.has_value());
    EXPECT_STATUS(status_out.value(), ZX_ERR_INVALID_ARGS);
  }

  // With kTestMtu == kMaxTxBufferSize (32768), tx_ep_ has 1 registered USB TX request.
  // Queue 3 valid TX frames: frame 1 is sent over FIDL, frame 2 enters pending_tx_queue_, and
  // frame 3 enters pending_tx_queue_ behind frame 2. Frame 2's completion callback re-enters
  // EthernetImplQueueTx without deadlocking on mutex_.
  std::vector<uint8_t> tx_buf1, tx_buf2, tx_buf3, reentrant_tx_buf;
  std::optional<zx_status_t> tx_status1, tx_status2, tx_status3, reentrant_tx_status;
  struct ReentrantTxContext {
    usb_cdc_ecm::UsbCdcEcm* drv;
    ethernet_netbuf_t* reentrant_netbuf;
    std::optional<zx_status_t>* status_out;
    std::optional<zx_status_t>* reentrant_status_out;
  } reentrant_ctx = {
      .drv = drv,
      .reentrant_netbuf = make_netbuf(reentrant_tx_buf, payload.data(), payload.size()),
      .status_out = &tx_status2,
      .reentrant_status_out = &reentrant_tx_status,
  };
  auto reentrant_tx_cb = [](void* cookie, zx_status_t status, ethernet_netbuf_t* netbuf) {
    auto* ctx = static_cast<ReentrantTxContext*>(cookie);
    *ctx->status_out = status;
    ctx->drv->EthernetImplQueueTx(
        0, ctx->reentrant_netbuf,
        [](void* inner_cookie, zx_status_t inner_status, ethernet_netbuf_t* inner_netbuf) {
          *static_cast<std::optional<zx_status_t>*>(inner_cookie) = inner_status;
        },
        ctx->reentrant_status_out);
  };
  drv->EthernetImplQueueTx(0, make_netbuf(tx_buf1, payload.data(), payload.size()), tx_cb,
                           &tx_status1);
  drv->EthernetImplQueueTx(0, make_netbuf(tx_buf2, payload.data(), payload.size()), reentrant_tx_cb,
                           &reentrant_ctx);
  drv->EthernetImplQueueTx(0, make_netbuf(tx_buf3, payload.data(), payload.size()), tx_cb,
                           &tx_status3);
  ASSERT_TRUE(tx_status1.has_value());
  EXPECT_OK(tx_status1.value());
  EXPECT_FALSE(tx_status2.has_value());
  EXPECT_FALSE(tx_status3.has_value());
  EXPECT_FALSE(reentrant_tx_status.has_value());
  RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestTxEpAddr) == 1u; });
  zx::result<std::vector<uint8_t>> tx_bytes = ReadFrontData(kTestTxEpAddr);
  ASSERT_OK(tx_bytes.status_value());
  EXPECT_EQ(*tx_bytes, payload);

  // Completing the first USB TX request with ZX_ERR_IO_REFUSED resets the TX endpoint, drains
  // frame 2 from pending_tx_queue_, and leaves frame 3 + reentrant_tx_buf queued.
  ASSERT_TRUE(CompleteNext(kTestTxEpAddr, ZX_ERR_IO_REFUSED));
  RunUntilEvent(driver_test(),
                [&] { return tx_status2.has_value() && QueuedCount(kTestTxEpAddr) == 1u; });
  EXPECT_EQ(ResetEndpointCount(kTestTxEpAddr), 1u);
  EXPECT_EQ(drv->tx_endpoint_delay_for_testing(), 0u);
  EXPECT_OK(tx_status2.value());
  EXPECT_FALSE(tx_status3.has_value());
  EXPECT_FALSE(reentrant_tx_status.has_value());

  // Completing the second USB TX request with ZX_ERR_IO_INVALID resets the TX endpoint, increases
  // tx_endpoint_delay_ to 10 usec, and drains frame 3.
  ASSERT_TRUE(CompleteNext(kTestTxEpAddr, ZX_ERR_IO_INVALID));
  RunUntilEvent(driver_test(),
                [&] { return tx_status3.has_value() && QueuedCount(kTestTxEpAddr) == 1u; });
  EXPECT_EQ(ResetEndpointCount(kTestTxEpAddr), 2u);
  EXPECT_EQ(drv->tx_endpoint_delay_for_testing(), 10u);
  EXPECT_OK(tx_status3.value());
  EXPECT_FALSE(reentrant_tx_status.has_value());

  // EthernetImplStop() must drain the remaining re-entrantly queued frame with ZX_ERR_UNAVAILABLE.
  drv->EthernetImplStop();
  ASSERT_TRUE(reentrant_tx_status.has_value());
  EXPECT_STATUS(reentrant_tx_status.value(), ZX_ERR_UNAVAILABLE);

  // Return the in-flight USB TX request (frame 3) to tx_ep_.
  ASSERT_TRUE(CompleteNext(kTestTxEpAddr, ZX_OK, payload.size()));
  FlushDriverAndEnv(driver_test());

  // Restart EthernetImpl and queue two TX packets so the second is in pending_tx_queue_ when
  // Stop() is called.
  ASSERT_OK(drv->EthernetImplStart(&ifc));
  std::vector<uint8_t> buf4, buf5;
  std::optional<zx_status_t> tx4_status, tx5_status;
  drv->EthernetImplQueueTx(0, make_netbuf(buf4, payload.data(), payload.size()), tx_cb,
                           &tx4_status);
  ASSERT_TRUE(tx4_status.has_value());
  EXPECT_OK(tx4_status.value());
  RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestTxEpAddr) == 1u; });

  drv->EthernetImplQueueTx(0, make_netbuf(buf5, payload.data(), payload.size()), tx_cb,
                           &tx5_status);
  EXPECT_FALSE(tx5_status.has_value());

  ASSERT_OK(driver_test().StopDriver().status_value());
  driver_started_ = false;
  FlushDriverAndEnv(driver_test());

  // Stop() releases leftover pending_tx_queue_ entries without invoking callbacks owned by an
  // already-unbound client.
  EXPECT_FALSE(tx5_status.has_value());
  EXPECT_EQ(CancelAllCount(kTestTxEpAddr), 1u);

  // QueueTx after Stop() while unbound_ is set must fail immediately with ZX_ERR_IO_NOT_PRESENT.
  std::vector<uint8_t> buf6;
  std::optional<zx_status_t> tx6_status;
  drv->EthernetImplQueueTx(0, make_netbuf(buf6, payload.data(), payload.size()), tx_cb,
                           &tx6_status);
  ASSERT_TRUE(tx6_status.has_value());
  EXPECT_STATUS(tx6_status.value(), ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(UsbCdcEcmDriverTest, InterruptTaskErrorRecoveryAndNotificationEdgeCases) {
  ASSERT_EQ(QueuedCount(kTestIntEpAddr), 1u);

  // 1. Short interrupt packet (< sizeof(usb_cdc_notification_t)) is ignored and requeued.
  {
    const size_t prev_total = TotalQueuedCount(kTestIntEpAddr);
    ASSERT_TRUE(CompleteNext(kTestIntEpAddr, ZX_OK, std::vector<uint8_t>{0xa1, 0x00, 0x01, 0x00}));
    RunUntilEvent(driver_test(),
                  [&] { return TotalQueuedCount(kTestIntEpAddr) == prev_total + 1; });
    ASSERT_EQ(QueuedCount(kTestIntEpAddr), 1u);
  }

  // 2. CONNECTION_SPEED_CHANGE with invalid wLength (!= 8) or truncated payload
  // (actual < sizeof(usb_cdc_speed_change_notification_t)) is ignored and requeued.
  struct InvalidSpeedChangeCase {
    uint16_t w_length;
    size_t actual;
  };
  for (const auto& test_case : {
           InvalidSpeedChangeCase{
               .w_length = 4,
               .actual = sizeof(usb_cdc_speed_change_notification_t),
           },
           InvalidSpeedChangeCase{
               .w_length = 8,
               .actual = sizeof(usb_cdc_notification_t),
           },
       }) {
    const size_t prev_total = TotalQueuedCount(kTestIntEpAddr);
    usb_cdc_speed_change_notification_t bad_speed = {
        .notification = {
            .bmRequestType = kClassInterfaceIn,
            .bNotification =
                fidl::ToUnderlying(fdescriptor::CdcNotification::kConnectionSpeedChange),
            .wValue = 0,
            .wIndex = 0,
            .wLength = test_case.w_length,
        },
        .downlink_br = 987'654'321u,
        .uplink_br = 123'456'789u,
    };
    ASSERT_TRUE(CompleteNext(kTestIntEpAddr, ZX_OK, ToBytes(bad_speed), test_case.actual));
    RunUntilEvent(driver_test(),
                  [&] { return TotalQueuedCount(kTestIntEpAddr) == prev_total + 1; });
    EXPECT_EQ(driver_test().driver()->us_bps(), 0u);
    EXPECT_EQ(driver_test().driver()->ds_bps(), 0u);
    ASSERT_EQ(QueuedCount(kTestIntEpAddr), 1u);
  }

  // 3. Unrecognized notification type is ignored and requeued.
  {
    const size_t prev_total = TotalQueuedCount(kTestIntEpAddr);
    usb_cdc_notification_t unknown_notif = {
        .bmRequestType = kClassInterfaceIn,
        .bNotification = 0x99,
        .wValue = 0,
        .wIndex = 0,
        .wLength = 0,
    };
    ASSERT_TRUE(CompleteNext(kTestIntEpAddr, ZX_OK, ToBytes(unknown_notif)));
    RunUntilEvent(driver_test(),
                  [&] { return TotalQueuedCount(kTestIntEpAddr) == prev_total + 1; });
    ASSERT_EQ(QueuedCount(kTestIntEpAddr), 1u);
  }

  // 4. ZX_ERR_IO_REFUSED and ZX_ERR_IO_INVALID reset the interrupt endpoint and requeue.
  for (zx_status_t err : {ZX_ERR_IO_REFUSED, ZX_ERR_IO_INVALID}) {
    const size_t before_resets = ResetEndpointCount(kTestIntEpAddr);
    const size_t prev_total = TotalQueuedCount(kTestIntEpAddr);
    ASSERT_TRUE(CompleteNext(kTestIntEpAddr, err));
    RunUntilEvent(driver_test(),
                  [&] { return TotalQueuedCount(kTestIntEpAddr) == prev_total + 1; });
    EXPECT_EQ(ResetEndpointCount(kTestIntEpAddr), before_resets + 1);
    ASSERT_EQ(QueuedCount(kTestIntEpAddr), 1u);
  }

  // 5. Generic error status (e.g. ZX_ERR_IO) logs and requeues without resetting the endpoint.
  {
    const size_t before_resets = ResetEndpointCount(kTestIntEpAddr);
    const size_t prev_total = TotalQueuedCount(kTestIntEpAddr);
    ASSERT_TRUE(CompleteNext(kTestIntEpAddr, ZX_ERR_IO));
    RunUntilEvent(driver_test(),
                  [&] { return TotalQueuedCount(kTestIntEpAddr) == prev_total + 1; });
    EXPECT_EQ(ResetEndpointCount(kTestIntEpAddr), before_resets);
    ASSERT_EQ(QueuedCount(kTestIntEpAddr), 1u);
  }

  // 6. Terminal error status (ZX_ERR_IO_NOT_PRESENT) stops rescheduling the interrupt request.
  {
    const size_t prev_total = TotalQueuedCount(kTestIntEpAddr);
    ASSERT_TRUE(CompleteNext(kTestIntEpAddr, ZX_ERR_IO_NOT_PRESENT));
    FlushDriverAndEnv(driver_test());
    EXPECT_EQ(TotalQueuedCount(kTestIntEpAddr), prev_total);
    EXPECT_EQ(QueuedCount(kTestIntEpAddr), 0u);
  }
}

TEST_F(UsbCdcEcmDriverTest, EthernetIfcRxTxCompletionAndPacketFilterPaths) {
  usb_cdc_ecm::UsbCdcEcm* drv = driver_test().driver();

  ethernet_info_t info = {};
  EXPECT_STATUS(drv->EthernetImplQuery(1, &info), ZX_ERR_INVALID_ARGS);
  ASSERT_OK(drv->EthernetImplQuery(0, &info));
  EXPECT_EQ(info.mtu, kTestMtu);
  for (uint8_t byte : info.mac) {
    EXPECT_EQ(byte, 0xffu);
  }

  // Verify SetParam for promiscuous mode on/off, ControlOut error propagation without mutating
  // rx_packet_filter_, and unsupported parameter handling.
  EXPECT_OK(drv->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 1, nullptr, 0));
  EXPECT_NE(LastPacketFilter() & fdescriptor::kCdcPacketTypePromiscuous, 0);
  SetControlOutStatus(ZX_ERR_IO);
  EXPECT_STATUS(drv->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 0, nullptr, 0), ZX_ERR_IO);
  SetControlOutStatus(ZX_OK);
  // Because turning promiscuous off failed, promiscuous bit must still be preserved when re-sent
  // (e.g., turning it on again sends the filter with promiscuous set, then turning it off clears
  // it cleanly).
  EXPECT_NE(LastPacketFilter() & fdescriptor::kCdcPacketTypePromiscuous, 0);
  EXPECT_OK(drv->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 0, nullptr, 0));
  EXPECT_EQ(LastPacketFilter() & fdescriptor::kCdcPacketTypePromiscuous, 0);

  SetControlOutStatus(ZX_ERR_IO);
  EXPECT_STATUS(drv->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 1, nullptr, 0), ZX_ERR_IO);
  SetControlOutStatus(ZX_OK);
  EXPECT_STATUS(drv->EthernetImplSetParam(0xffffu, 1, nullptr, 0), ZX_ERR_NOT_SUPPORTED);

  struct IfcState {
    std::vector<uint32_t> status_history;
    std::vector<std::vector<uint8_t>> received_frames;
  } ifc_state;

  ethernet_ifc_protocol_ops_t ifc_ops = {
      .status = [](void* ctx, uint32_t status) {
        static_cast<IfcState*>(ctx)->status_history.push_back(status);
      },
      .recv = [](void* ctx, const uint8_t* data_buffer, size_t data_size, uint32_t flags) {
        static_cast<IfcState*>(ctx)->received_frames.emplace_back(data_buffer,
                                                                  data_buffer + data_size);
      },
  };
  ethernet_ifc_protocol_t ifc = {.ops = &ifc_ops, .ctx = &ifc_state};
  ASSERT_OK(drv->EthernetImplStart(&ifc));
  EXPECT_STATUS(drv->EthernetImplStart(&ifc), ZX_ERR_ALREADY_BOUND);
  ASSERT_EQ(ifc_state.status_history.size(), 1u);
  EXPECT_EQ(ifc_state.status_history.back(), 0u);

  // Transition online via NETWORK_CONNECTION notification.
  ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(true));
  ASSERT_EQ(ifc_state.status_history.size(), 2u);
  EXPECT_EQ(ifc_state.status_history.back(), ETHERNET_STATUS_ONLINE);
  constexpr size_t kRxQueued = usb_cdc_ecm::UsbCdcEcm::kMaxRxRequests;
  RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestRxEpAddr) == kRxQueued; });

  // Duplicate online notification is a no-op.
  ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(true));
  EXPECT_EQ(ifc_state.status_history.size(), 2u);

  // Re-binding EthernetImpl while already online immediately reports ETHERNET_STATUS_ONLINE.
  drv->EthernetImplStop();
  ASSERT_OK(drv->EthernetImplStart(&ifc));
  ASSERT_EQ(ifc_state.status_history.size(), 3u);
  EXPECT_EQ(ifc_state.status_history.back(), ETHERNET_STATUS_ONLINE);

  // Exercise ReadComplete with ZX_ERR_IO_REFUSED, ZX_ERR_IO_INVALID, ZX_ERR_IO, ZX_OK (verifying
  // exact VMO payload bytes), and ZX_ERR_IO_NOT_PRESENT.
  {
    const size_t prev_total = TotalQueuedCount(kTestRxEpAddr);
    ASSERT_TRUE(CompleteNext(kTestRxEpAddr, ZX_ERR_IO_REFUSED));
    RunUntilEvent(driver_test(), [&] { return TotalQueuedCount(kTestRxEpAddr) == prev_total + 1; });
    EXPECT_EQ(ResetEndpointCount(kTestRxEpAddr), 1u);
    EXPECT_EQ(drv->rx_endpoint_delay_for_testing(), 0u);
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), kRxQueued);
  }
  {
    const size_t prev_total = TotalQueuedCount(kTestRxEpAddr);
    ASSERT_TRUE(CompleteNext(kTestRxEpAddr, ZX_ERR_IO_INVALID));
    RunUntilEvent(driver_test(), [&] { return TotalQueuedCount(kTestRxEpAddr) == prev_total + 1; });
    EXPECT_EQ(ResetEndpointCount(kTestRxEpAddr), 2u);
    EXPECT_EQ(drv->rx_endpoint_delay_for_testing(), 10u);
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), kRxQueued);
  }
  {
    const size_t prev_total = TotalQueuedCount(kTestRxEpAddr);
    ASSERT_TRUE(CompleteNext(kTestRxEpAddr, ZX_ERR_IO));
    RunUntilEvent(driver_test(), [&] { return TotalQueuedCount(kTestRxEpAddr) == prev_total + 1; });
    EXPECT_EQ(ResetEndpointCount(kTestRxEpAddr), 2u);
    EXPECT_EQ(drv->rx_endpoint_delay_for_testing(), 10u);
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), kRxQueued);
  }
  {
    const size_t prev_total = TotalQueuedCount(kTestRxEpAddr);
    const std::vector<uint8_t> frame = {0xde, 0xad, 0xbe, 0xef, 0x01, 0x02};
    ASSERT_TRUE(CompleteNext(kTestRxEpAddr, ZX_OK, frame));
    RunUntilEvent(driver_test(), [&] { return TotalQueuedCount(kTestRxEpAddr) == prev_total + 1; });
    ASSERT_EQ(ifc_state.received_frames.size(), 1u);
    EXPECT_EQ(ifc_state.received_frames[0], frame);
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), kRxQueued);
  }
  {
    const size_t prev_total = TotalQueuedCount(kTestRxEpAddr);
    ASSERT_TRUE(CompleteNext(kTestRxEpAddr, ZX_ERR_IO_NOT_PRESENT));
    FlushDriverAndEnv(driver_test());
    EXPECT_EQ(TotalQueuedCount(kTestRxEpAddr), prev_total);
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), kRxQueued - 1);
  }

  // Transition offline via NETWORK_CONNECTION (wValue = 0), and verify duplicate offline is a
  // no-op.
  ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(false));
  ASSERT_EQ(ifc_state.status_history.size(), 4u);
  EXPECT_EQ(ifc_state.status_history.back(), 0u);
  ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(false));
  EXPECT_EQ(ifc_state.status_history.size(), 4u);
}

TEST_F(UsbCdcEcmDriverTest, StopWaitsForInFlightTxCompletion) {
  usb_cdc_ecm::UsbCdcEcm* drv = driver_test().driver();
  ethernet_info_t info = {};
  ASSERT_NO_FATAL_FAILURE(StartNoOpEthernet(drv, &info));

  const uint8_t payload[64] = {0xaa, 0xbb, 0xcc, 0xdd};
  struct BlockingTxState {
    sync_completion_t entered;
    sync_completion_t allow_exit;
    std::atomic<bool> exited{false};
    std::atomic<zx_status_t> status{ZX_ERR_INTERNAL};
  } tx_state;

  TestTxFrame frame1;
  auto blocking_tx_cb = [](void* cookie, zx_status_t status, ethernet_netbuf_t*) {
    auto* state = static_cast<BlockingTxState*>(cookie);
    state->status.store(status, std::memory_order_release);
    sync_completion_signal(&state->entered);
    sync_completion_wait(&state->allow_exit, ZX_TIME_INFINITE);
    state->exited.store(true, std::memory_order_release);
  };

  // Run EthernetImplQueueTx off-dispatcher and hold inside its completion callback while
  // tx_completions_in_progress_ == 1.
  std::thread tx_thread([&] {
    QueueTestTxFrame(drv, info.netbuf_size, &frame1, payload, sizeof(payload), blocking_tx_cb,
                     &tx_state);
  });
  auto join_tx_thread = fit::defer([&] {
    sync_completion_signal(&tx_state.allow_exit);
    if (tx_thread.joinable()) {
      tx_thread.join();
    }
  });

  sync_completion_wait(&tx_state.entered, ZX_TIME_INFINITE);
  EXPECT_OK(tx_state.status.load(std::memory_order_acquire));

  // Latch tx_aborted_ = true via a terminal completion on the already-queued TX request so
  // side-effect-free probe QueueTx calls distinguish running (ZX_ERR_UNAVAILABLE), EthernetImplStop
  // entered (ZX_ERR_BAD_STATE), and Stop() entered (ZX_ERR_IO_NOT_PRESENT).
  RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestTxEpAddr) == 1u; });
  ASSERT_TRUE(CompleteNext(kTestTxEpAddr, ZX_ERR_IO_NOT_PRESENT));
  FlushDriverAndEnv(driver_test());

  auto probe_tx_status = [&] -> zx_status_t {
    TestTxFrame probe;
    QueueTestTxFrame(drv, info.netbuf_size, &probe, payload, sizeof(payload));
    ZX_ASSERT(probe.status.has_value());
    return *probe.status;
  };
  ASSERT_STATUS(probe_tx_status(), ZX_ERR_UNAVAILABLE);

  // Start EthernetImplStop() on a background thread and wait deterministically until it has cleared
  // ethernet_ifc_.ops and entered tx_completions_done_.Wait(&mutex_).
  std::atomic<bool> eth_stop_done{false};
  std::thread eth_stop_thread([&] {
    drv->EthernetImplStop();
    eth_stop_done.store(true, std::memory_order_release);
  });
  auto join_eth_stop_thread = fit::defer([&] {
    sync_completion_signal(&tx_state.allow_exit);
    if (eth_stop_thread.joinable()) {
      eth_stop_thread.join();
    }
  });

  while (probe_tx_status() != ZX_ERR_BAD_STATE) {
    std::this_thread::yield();
  }
  EXPECT_FALSE(eth_stop_done.load(std::memory_order_acquire));

  // Grab the thread-safe FIDL server pointer before spawning |unblock_thread| so the background
  // thread inspects cancel counters directly without calling RunInEnvironmentTypeContext() while
  // the main thread is inside StopDriver().
  FakeUsbFidlServer* fidl_server = nullptr;
  driver_test().RunInEnvironmentTypeContext(
      [&](UsbCdcEcmTestEnvironment& env) { fidl_server = &env.usb_fidl_server(); });

  // Spawn an observer thread that waits until Stop() sets unbound_ = true and blocks in
  // tx_completions_done_.Wait(&mutex_) before calling CancelAll, verifies Stop() has not proceeded
  // past the wait, and then releases the in-flight TX completion callback.
  std::atomic<bool> abort_unblock{false};
  std::atomic<bool> observed_stop_waiting{false};
  size_t int_cancels_while_waiting = 0;
  size_t rx_cancels_while_waiting = 0;
  size_t tx_cancels_while_waiting = 0;
  bool eth_stop_done_while_waiting = true;
  bool tx_exited_while_waiting = true;
  std::thread unblock_thread([&] {
    while (!abort_unblock.load(std::memory_order_acquire) &&
           probe_tx_status() != ZX_ERR_IO_NOT_PRESENT) {
      std::this_thread::yield();
    }
    if (!abort_unblock.load(std::memory_order_acquire)) {
      int_cancels_while_waiting = fidl_server->Endpoint(kTestIntEpAddr).CancelAllCount();
      rx_cancels_while_waiting = fidl_server->Endpoint(kTestRxEpAddr).CancelAllCount();
      tx_cancels_while_waiting = fidl_server->Endpoint(kTestTxEpAddr).CancelAllCount();
      eth_stop_done_while_waiting = eth_stop_done.load(std::memory_order_acquire);
      tx_exited_while_waiting = tx_state.exited.load(std::memory_order_acquire);
      observed_stop_waiting.store(true, std::memory_order_release);
    }
    sync_completion_signal(&tx_state.allow_exit);
  });
  auto join_unblock_thread = fit::defer([&] {
    abort_unblock.store(true, std::memory_order_release);
    sync_completion_signal(&tx_state.allow_exit);
    if (unblock_thread.joinable()) {
      unblock_thread.join();
    }
  });

  ASSERT_OK(driver_test().StopDriver().status_value());
  driver_started_ = false;

  join_unblock_thread.call();
  join_eth_stop_thread.call();
  join_tx_thread.call();

  EXPECT_TRUE(observed_stop_waiting.load(std::memory_order_acquire));
  EXPECT_EQ(int_cancels_while_waiting, 0u);
  EXPECT_EQ(rx_cancels_while_waiting, 0u);
  EXPECT_EQ(tx_cancels_while_waiting, 0u);
  EXPECT_FALSE(eth_stop_done_while_waiting);
  EXPECT_FALSE(tx_exited_while_waiting);
  EXPECT_TRUE(tx_state.exited.load(std::memory_order_acquire));
  EXPECT_TRUE(eth_stop_done.load(std::memory_order_acquire));
  EXPECT_EQ(CancelAllCount(kTestIntEpAddr), 1u);
  EXPECT_EQ(CancelAllCount(kTestRxEpAddr), 1u);
  EXPECT_EQ(CancelAllCount(kTestTxEpAddr), 1u);
}

TEST(UsbCdcEcmStartTest, StartWithIadSkipsClaimingAdditionalInterfaces) {
  DriverTest driver_test;

  std::vector<uint8_t> iad_descriptors;
  usb_interface_assoc_descriptor_t iad = {
      .b_length = sizeof(usb_interface_assoc_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterfaceAssociation),
      .b_first_interface = 0,
      .b_interface_count = 2,
      .b_function_class = fidl::ToUnderlying(fdescriptor::UsbClass::kComm),
      .b_function_sub_class = fidl::ToUnderlying(fdescriptor::CdcSubclass::kEthernet),
      .b_function_protocol = 0,
      .i_function = 0,
  };
  const auto* iad_bytes = reinterpret_cast<const uint8_t*>(&iad);
  iad_descriptors.insert(iad_descriptors.end(), iad_bytes, iad_bytes + sizeof(iad));
  std::vector<uint8_t> base_descriptors = BuildValidCdcEcmDescriptors();
  iad_descriptors.insert(iad_descriptors.end(), base_descriptors.begin(), base_descriptors.end());

  // Simulate a sibling CDC data interface belonging to a subsequent composite function; Start()
  // must not claim it when the CDC-ECM data interface is already part of usb_'s descriptors.
  usb_interface_info_descriptor_t sibling_cdc_ifc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = 2,
      .b_alternate_setting = 0,
      .b_num_endpoints = 0,
      .b_interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kCdc),
      .b_interface_sub_class = 0,
      .b_interface_protocol = 0,
      .i_interface = 0,
  };
  const auto* sibling_bytes = reinterpret_cast<const uint8_t*>(&sibling_cdc_ifc);
  std::vector<uint8_t> additional(sibling_bytes, sibling_bytes + sizeof(sibling_cdc_ifc));

  driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    env.usb_fidl_server().set_descriptors(std::move(iad_descriptors));
    env.composite_server().set_additional_descriptors(std::move(additional));
  });

  ASSERT_OK(driver_test.StartDriver().status_value());
  RunUntilEvent(driver_test, [&] { return GetQueuedCount(driver_test, kTestIntEpAddr) == 1u; });

  size_t claimed = 0;
  std::vector<uint8_t> connected;
  driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    claimed = env.composite_server().claimed_interface_count();
    connected = env.usb_fidl_server().ConnectedEndpoints();
  });
  EXPECT_EQ(claimed, 0u);
  EXPECT_EQ(connected, (std::vector<uint8_t>{kTestIntEpAddr, kTestTxEpAddr, kTestRxEpAddr}));
  ASSERT_OK(driver_test.StopDriver().status_value());
}

TEST(UsbCdcEcmStartTest, StartWithoutIadClaimsAdditionalDataInterfaces) {
  DriverTest driver_test;

  driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    env.usb_fidl_server().set_descriptors(BuildCommDescriptors());
    env.composite_server().set_additional_descriptors(BuildDataDescriptors());
  });

  ASSERT_OK(driver_test.StartDriver().status_value());
  RunUntilEvent(driver_test, [&] { return GetQueuedCount(driver_test, kTestIntEpAddr) == 1u; });

  size_t claimed = 0;
  std::vector<uint8_t> connected;
  driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    claimed = env.composite_server().claimed_interface_count();
    connected = env.usb_fidl_server().ConnectedEndpoints();
  });
  EXPECT_EQ(claimed, 1u);
  EXPECT_EQ(connected, (std::vector<uint8_t>{kTestIntEpAddr, kTestTxEpAddr, kTestRxEpAddr}));
  ASSERT_OK(driver_test.StopDriver().status_value());
}

TEST(UsbCdcEcmStartTest, StartFailsWithInvalidMtu) {
  struct InvalidDescriptorCase {
    uint16_t mtu;
    uint16_t int_max_packet_size;
    zx_status_t expected_status;
  };
  for (const InvalidDescriptorCase& test_case : {
           InvalidDescriptorCase{
               .mtu = 0,
               .int_max_packet_size = kTestIntMaxPacketSize,
               .expected_status = ZX_ERR_NOT_SUPPORTED,
           },
           InvalidDescriptorCase{
               .mtu = 32769 /* kMaxTxBufferSize + 1 */,
               .int_max_packet_size = kTestIntMaxPacketSize,
               .expected_status = ZX_ERR_NO_MEMORY,
           },
           InvalidDescriptorCase{
               .mtu = kTestMtu,
               .int_max_packet_size = 0,
               .expected_status = ZX_ERR_NOT_SUPPORTED,
           },
       }) {
    SCOPED_TRACE(::testing::Message()
                 << "mtu=" << test_case.mtu << " int_mps=" << test_case.int_max_packet_size);
    DriverTest driver_test;

    driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      env.usb_fidl_server().set_descriptors(
          BuildValidCdcEcmDescriptors(test_case.mtu, test_case.int_max_packet_size));
    });

    zx::result<> start_result = driver_test.StartDriver();
    if (start_result.is_ok()) {
      EXPECT_OK(driver_test.StopDriver().status_value());
    }
    EXPECT_STATUS(start_result.status_value(), test_case.expected_status);

    size_t control_out_count = 0;
    size_t set_interface_count = 0;
    std::vector<uint8_t> connected;
    driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      control_out_count = env.usb_fidl_server().control_out_count();
      set_interface_count = env.usb_fidl_server().set_interface_count();
      connected = env.usb_fidl_server().ConnectedEndpoints();
    });
    EXPECT_EQ(control_out_count, 0u);
    EXPECT_EQ(set_interface_count, 0u);
    EXPECT_EQ(driver_test.driver()->rx_packet_filter_for_testing(), 0u);
    EXPECT_TRUE(connected.empty());
  }
}

TEST(UsbCdcEcmStartTest, StartFailsWhenGetDescriptorsReturnsError) {
  DriverTest driver_test;

  driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    env.usb_fidl_server().set_get_descriptors_status(ZX_ERR_IO);
  });

  zx::result<> start_result = driver_test.StartDriver();
  if (start_result.is_ok()) {
    EXPECT_OK(driver_test.StopDriver().status_value());
  }
  EXPECT_STATUS(start_result.status_value(), ZX_ERR_IO);

  std::vector<uint8_t> connected;
  driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    connected = env.usb_fidl_server().ConnectedEndpoints();
  });
  EXPECT_TRUE(connected.empty());
}

TEST(UsbCdcEcmStartTest, StartFailsWhenInitialPacketFilterFails) {
  DriverTest driver_test;

  driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    env.usb_fidl_server().set_control_out_status(ZX_ERR_IO);
  });

  zx::result<> start_result = driver_test.StartDriver();
  if (start_result.is_ok()) {
    EXPECT_OK(driver_test.StopDriver().status_value());
  }
  EXPECT_STATUS(start_result.status_value(), ZX_ERR_IO);

  uint16_t packet_filter = 0;
  driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    packet_filter = env.usb_fidl_server().last_packet_filter();
  });
  EXPECT_EQ(packet_filter, 0u);
  EXPECT_EQ(driver_test.driver()->rx_packet_filter_for_testing(), 0u);
}

TEST(UsbCdcEcmStartTest, StartCapsRequestCountsForSmallMtu) {
  DriverTest driver_test;

  driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    env.usb_fidl_server().set_descriptors(BuildValidCdcEcmDescriptors(/*mtu=*/1));
  });

  ASSERT_OK(driver_test.StartDriver().status_value());
  auto stop_driver = fit::defer([&] { EXPECT_OK(driver_test.StopDriver().status_value()); });
  RunUntilEvent(driver_test, [&] { return GetQueuedCount(driver_test, kTestIntEpAddr) == 1u; });

  // Verify the TX pool is capped at kMaxTxRequests (64) with request.short_() == true.
  usb_cdc_ecm::UsbCdcEcm* drv = driver_test.driver();
  ethernet_info_t info = {};
  ASSERT_OK(drv->EthernetImplQuery(0, &info));
  ASSERT_GE(info.netbuf_size, sizeof(ethernet_netbuf_t));
  EXPECT_EQ(info.mtu, 1u);
  ethernet_ifc_protocol_t ifc = NoOpEthernetIfc();
  ASSERT_OK(drv->EthernetImplStart(&ifc));

  constexpr size_t kExpectedMaxTxRequests = usb_cdc_ecm::UsbCdcEcm::kMaxTxRequests;
  constexpr size_t kExpectedMaxRxRequests = usb_cdc_ecm::UsbCdcEcm::kMaxRxRequests;
  uint8_t payload[1] = {0x42};
  std::vector<TestTxFrame> frames(kExpectedMaxTxRequests + 1);
  auto stop_eth = fit::defer([&] { drv->EthernetImplStop(); });
  for (TestTxFrame& frame : frames) {
    QueueTestTxFrame(drv, info.netbuf_size, &frame, payload, sizeof(payload));
  }
  RunUntilEvent(driver_test, [&] {
    return GetQueuedCount(driver_test, kTestTxEpAddr) == kExpectedMaxTxRequests;
  });

  std::optional<bool> tx_short;
  driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    tx_short = env.usb_fidl_server().Endpoint(kTestTxEpAddr).FrontShort();
  });
  EXPECT_EQ(tx_short, true);
  const std::optional<zx_status_t> last_queued_status = frames[kExpectedMaxTxRequests - 1].status;
  ASSERT_TRUE(last_queued_status.has_value());
  EXPECT_OK(last_queued_status.value());
  EXPECT_FALSE(frames[kExpectedMaxTxRequests].status.has_value());
  stop_eth.call();
  const std::optional<zx_status_t> pending_status = frames[kExpectedMaxTxRequests].status;
  ASSERT_TRUE(pending_status.has_value());
  EXPECT_STATUS(pending_status.value(), ZX_ERR_UNAVAILABLE);

  // Transition online and verify the RX pool is capped at kMaxRxRequests (64) with
  // request.short_().value_or(false) == false.
  ASSERT_NO_FATAL_FAILURE(SendNetworkConnectionNotification(driver_test, true));
  RunUntilEvent(driver_test, [&] {
    return GetQueuedCount(driver_test, kTestRxEpAddr) == kExpectedMaxRxRequests;
  });

  std::optional<bool> rx_short;
  driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    rx_short = env.usb_fidl_server().Endpoint(kTestRxEpAddr).FrontShort();
  });
  EXPECT_EQ(rx_short, false);

  stop_driver.cancel();
  ASSERT_OK(driver_test.StopDriver().status_value());
}

TEST_F(UsbCdcEcmDriverTest, ReadCompleteInvalidIncrementsAndCapsRxDelay) {
  usb_cdc_ecm::UsbCdcEcm* drv = driver_test().driver();
  EXPECT_EQ(drv->rx_endpoint_delay_for_testing(), 0u);

  ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(true));
  constexpr size_t kRxPoolSize = usb_cdc_ecm::UsbCdcEcm::kMaxRxRequests;
  RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestRxEpAddr) == kRxPoolSize; });

  // Healthy ZX_OK completion leaves RX delay at 0.
  {
    const size_t prev_total = TotalQueuedCount(kTestRxEpAddr);
    ASSERT_TRUE(CompleteNext(kTestRxEpAddr, ZX_OK));
    RunUntilEvent(driver_test(), [&] { return TotalQueuedCount(kTestRxEpAddr) == prev_total + 1; });
    EXPECT_EQ(drv->rx_endpoint_delay_for_testing(), 0u);
    EXPECT_EQ(ResetEndpointCount(kTestRxEpAddr), 0u);
  }

  // Single ZX_ERR_IO_INVALID increments RX delay by 10 usec.
  {
    const size_t prev_total = TotalQueuedCount(kTestRxEpAddr);
    ASSERT_TRUE(CompleteNext(kTestRxEpAddr, ZX_ERR_IO_INVALID));
    RunUntilEvent(driver_test(), [&] { return TotalQueuedCount(kTestRxEpAddr) == prev_total + 1; });
    EXPECT_EQ(drv->rx_endpoint_delay_for_testing(), 10u);
    EXPECT_EQ(ResetEndpointCount(kTestRxEpAddr), 1u);
  }

  // Batched OnCompletion with 4 ZX_ERR_IO_INVALID entries steps RX delay from 10 to 50 usec with
  // a single coalesced ResetEndpoint().
  {
    const size_t prev_total = TotalQueuedCount(kTestRxEpAddr);
    std::vector<CompletionSpec> batch(4, CompletionSpec::Status(ZX_ERR_IO_INVALID));
    ASSERT_TRUE(CompleteBatch(kTestRxEpAddr, batch));
    RunUntilEvent(driver_test(), [&] { return TotalQueuedCount(kTestRxEpAddr) == prev_total + 4; });
    EXPECT_EQ(drv->rx_endpoint_delay_for_testing(), 50u);
    EXPECT_EQ(ResetEndpointCount(kTestRxEpAddr), 2u);
  }

  // Batched OnCompletion with 7 ZX_ERR_IO_INVALID entries saturates RX delay at 100 usec without
  // overshooting, with a single coalesced ResetEndpoint().
  {
    const size_t prev_total = TotalQueuedCount(kTestRxEpAddr);
    std::vector<CompletionSpec> batch(7, CompletionSpec::Status(ZX_ERR_IO_INVALID));
    ASSERT_TRUE(CompleteBatch(kTestRxEpAddr, batch));
    RunUntilEvent(driver_test(), [&] { return TotalQueuedCount(kTestRxEpAddr) == prev_total + 7; });
    EXPECT_EQ(drv->rx_endpoint_delay_for_testing(), 100u);
    EXPECT_EQ(ResetEndpointCount(kTestRxEpAddr), 3u);
  }

  // Further ZX_ERR_IO_INVALID and ZX_OK completions remain capped at 100 usec and still requeue.
  for (zx_status_t status : {ZX_ERR_IO_INVALID, ZX_OK}) {
    const size_t prev_total = TotalQueuedCount(kTestRxEpAddr);
    ASSERT_TRUE(CompleteNext(kTestRxEpAddr, status));
    RunUntilEvent(driver_test(), [&] { return TotalQueuedCount(kTestRxEpAddr) == prev_total + 1; });
    EXPECT_EQ(drv->rx_endpoint_delay_for_testing(), 100u);
    EXPECT_EQ(ResetEndpointCount(kTestRxEpAddr), 4u);
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), kRxPoolSize);
  }
}

TEST(UsbCdcEcmStartTest, WriteCompleteInvalidIncrementsAndCapsTxDelay) {
  DriverTest driver_test;

  // Use a 1500-byte MTU so tx_ep_ allocates 21 USB TX requests, enabling batched completions.
  constexpr uint16_t kStandardMtu = 1500;
  driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    env.usb_fidl_server().set_descriptors(BuildValidCdcEcmDescriptors(kStandardMtu));
  });
  ASSERT_OK(driver_test.StartDriver().status_value());
  auto stop_driver = fit::defer([&] { EXPECT_OK(driver_test.StopDriver().status_value()); });
  RunUntilEvent(driver_test, [&] { return GetQueuedCount(driver_test, kTestIntEpAddr) == 1u; });

  usb_cdc_ecm::UsbCdcEcm* drv = driver_test.driver();
  EXPECT_EQ(drv->tx_endpoint_delay_for_testing(), 0u);

  ethernet_info_t info = {};
  ASSERT_NO_FATAL_FAILURE(StartNoOpEthernet(drv, &info));
  auto stop_eth = fit::defer([&] { drv->EthernetImplStop(); });

  const uint8_t payload[16] = {0x01, 0x02, 0x03, 0x04};
  constexpr size_t kTxBatchTotal = 14;
  std::vector<TestTxFrame> frames(kTxBatchTotal);
  for (TestTxFrame& frame : frames) {
    QueueTestTxFrame(drv, info.netbuf_size, &frame, payload, sizeof(payload));
    ASSERT_TRUE(frame.status.has_value());
    EXPECT_OK(frame.status.value());
  }
  RunUntilEvent(driver_test,
                [&] { return GetQueuedCount(driver_test, kTestTxEpAddr) == kTxBatchTotal; });

  auto complete_tx_batch = [&](const std::vector<CompletionSpec>& specs) {
    bool ok = false;
    driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      ok = env.usb_fidl_server().Endpoint(kTestTxEpAddr).CompleteBatch(specs);
    });
    return ok;
  };

  // Healthy ZX_OK completion leaves TX delay at 0.
  ASSERT_TRUE(complete_tx_batch({CompletionSpec::Status(ZX_OK, sizeof(payload))}));
  FlushDriverAndEnv(driver_test);
  EXPECT_EQ(drv->tx_endpoint_delay_for_testing(), 0u);
  EXPECT_EQ(GetResetEndpointCount(driver_test, kTestTxEpAddr), 0u);

  // Single ZX_ERR_IO_INVALID increments TX delay by 10 usec and resets once.
  ASSERT_TRUE(complete_tx_batch({CompletionSpec::Status(ZX_ERR_IO_INVALID)}));
  RunUntilEvent(driver_test, [&] { return drv->tx_endpoint_delay_for_testing() == 10u; });
  EXPECT_EQ(GetResetEndpointCount(driver_test, kTestTxEpAddr), 1u);

  // Batched OnCompletion with 4 ZX_ERR_IO_INVALID entries increments TX delay to 50 usec with a
  // single coalesced reset.
  ASSERT_TRUE(
      complete_tx_batch(std::vector<CompletionSpec>(4, CompletionSpec::Status(ZX_ERR_IO_INVALID))));
  RunUntilEvent(driver_test, [&] { return drv->tx_endpoint_delay_for_testing() == 50u; });
  EXPECT_EQ(GetResetEndpointCount(driver_test, kTestTxEpAddr), 2u);

  // Batched OnCompletion with 7 ZX_ERR_IO_INVALID entries clamps TX delay at 100 usec with a single
  // coalesced reset.
  ASSERT_TRUE(
      complete_tx_batch(std::vector<CompletionSpec>(7, CompletionSpec::Status(ZX_ERR_IO_INVALID))));
  RunUntilEvent(driver_test, [&] { return drv->tx_endpoint_delay_for_testing() == 100u; });
  EXPECT_EQ(GetResetEndpointCount(driver_test, kTestTxEpAddr), 3u);

  // Additional ZX_ERR_IO_INVALID remains clamped at 100 usec.
  ASSERT_TRUE(complete_tx_batch({CompletionSpec::Status(ZX_ERR_IO_INVALID)}));
  RunUntilEvent(driver_test,
                [&] { return GetResetEndpointCount(driver_test, kTestTxEpAddr) == 4u; });
  EXPECT_EQ(drv->tx_endpoint_delay_for_testing(), 100u);
  EXPECT_EQ(GetQueuedCount(driver_test, kTestTxEpAddr), 0u);

  // Subsequent TX request still succeeds with the capped delay active.
  TestTxFrame after_cap;
  QueueTestTxFrame(drv, info.netbuf_size, &after_cap, payload, sizeof(payload));
  ASSERT_TRUE(after_cap.status.has_value());
  EXPECT_OK(after_cap.status.value());
  RunUntilEvent(driver_test, [&] { return GetQueuedCount(driver_test, kTestTxEpAddr) == 1u; });

  stop_eth.call();
  stop_driver.cancel();
  ASSERT_OK(driver_test.StopDriver().status_value());
}

TEST_F(UsbCdcEcmDriverTest, NetworkConnectionOnlineRearmsParkedRxWhileOnline) {
  constexpr size_t kExpectedRxPoolSize = usb_cdc_ecm::UsbCdcEcm::kMaxRxRequests;
  usb_cdc_ecm::UsbCdcEcm* drv = driver_test().driver();
  std::vector<uint32_t> status_history;
  ethernet_ifc_protocol_t ifc = StatusHistoryEthernetIfc(&status_history);
  auto stop_eth = fit::defer([drv] { drv->EthernetImplStop(); });
  ASSERT_OK(drv->EthernetImplStart(&ifc));

  // Auto-complete all RX requests with ZX_ERR_CANCELED during the initial online transition so all
  // RX buffers become parked while online_ stays true.
  ResetAutoCompleteCount(kTestRxEpAddr);
  SetAutoCompleteStatus(kTestRxEpAddr, ZX_ERR_CANCELED);
  ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(true));
  RunUntilEvent(driver_test(),
                [&] { return AutoCompleteCount(kTestRxEpAddr) == kExpectedRxPoolSize; });
  SetAutoCompleteStatus(kTestRxEpAddr, std::nullopt);
  FlushDriverAndEnv(driver_test());
  EXPECT_EQ(QueuedCount(kTestRxEpAddr), 0u);
  ASSERT_EQ(status_history.size(), 2u);
  EXPECT_EQ(status_history.back(), ETHERNET_STATUS_ONLINE);

  // A duplicate online notification while all RX buffers are parked re-arms the entire pool without
  // emitting a duplicate online status callback.
  ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(true));
  RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestRxEpAddr) == kExpectedRxPoolSize; });
  EXPECT_EQ(status_history.size(), 2u);

  // A duplicate online notification also re-arms a partially parked pool.
  ASSERT_TRUE(CompleteNext(kTestRxEpAddr, ZX_ERR_BAD_STATE));
  FlushDriverAndEnv(driver_test());
  EXPECT_EQ(QueuedCount(kTestRxEpAddr), kExpectedRxPoolSize - 1);

  ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(true));
  RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestRxEpAddr) == kExpectedRxPoolSize; });
  EXPECT_EQ(status_history.size(), 2u);
}

TEST_F(UsbCdcEcmDriverTest, ReadCompleteParksBadStateAndRecoversOnOk) {
  constexpr size_t kExpectedRxPoolSize = usb_cdc_ecm::UsbCdcEcm::kMaxRxRequests;
  usb_cdc_ecm::UsbCdcEcm* drv = driver_test().driver();
  std::vector<uint32_t> status_history;
  ethernet_ifc_protocol_t ifc = StatusHistoryEthernetIfc(&status_history);
  auto stop_eth = fit::defer([drv] { drv->EthernetImplStop(); });
  ASSERT_OK(drv->EthernetImplStart(&ifc));
  ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(true));
  RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestRxEpAddr) == kExpectedRxPoolSize; });
  ASSERT_EQ(status_history, (std::vector<uint32_t>{0u, ETHERNET_STATUS_ONLINE}));

  // Park one RX buffer with ZX_ERR_BAD_STATE.
  {
    const size_t prev_total = TotalQueuedCount(kTestRxEpAddr);
    ASSERT_TRUE(CompleteNext(kTestRxEpAddr, ZX_ERR_BAD_STATE));
    FlushDriverAndEnv(driver_test());
    EXPECT_EQ(TotalQueuedCount(kTestRxEpAddr), prev_total);
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), kExpectedRxPoolSize - 1);
  }

  // Non-OK completions do not drain parked RX buffers.
  {
    const size_t prev_total = TotalQueuedCount(kTestRxEpAddr);
    ASSERT_TRUE(CompleteNext(kTestRxEpAddr, ZX_ERR_IO));
    RunUntilEvent(driver_test(), [&] { return TotalQueuedCount(kTestRxEpAddr) == prev_total + 1; });
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), kExpectedRxPoolSize - 1);
  }

  // ZX_OK completions while offline do not drain parked RX buffers.
  ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(false));
  {
    const size_t prev_total = TotalQueuedCount(kTestRxEpAddr);
    ASSERT_TRUE(CompleteNext(kTestRxEpAddr, ZX_OK));
    RunUntilEvent(driver_test(), [&] { return TotalQueuedCount(kTestRxEpAddr) == prev_total + 1; });
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), kExpectedRxPoolSize - 1);
  }

  // Going online drains the parked buffer, then park one again and verify a subsequent ZX_OK
  // completion while online re-arms it without a link bounce.
  ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(true));
  RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestRxEpAddr) == kExpectedRxPoolSize; });
  const size_t status_count_before_recovery = status_history.size();

  ASSERT_TRUE(CompleteNext(kTestRxEpAddr, ZX_ERR_BAD_STATE));
  FlushDriverAndEnv(driver_test());
  EXPECT_EQ(QueuedCount(kTestRxEpAddr), kExpectedRxPoolSize - 1);

  ASSERT_TRUE(CompleteNext(kTestRxEpAddr, ZX_OK));
  RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestRxEpAddr) == kExpectedRxPoolSize; });
  EXPECT_EQ(status_history.size(), status_count_before_recovery);
}

TEST_F(UsbCdcEcmDriverTest, ReadCompleteParksAsyncBadStateAndMarksOfflineOnExhaustion) {
  constexpr size_t kExpectedRxPoolSize = usb_cdc_ecm::UsbCdcEcm::kMaxRxRequests;
  usb_cdc_ecm::UsbCdcEcm* drv = driver_test().driver();
  std::vector<uint32_t> status_history;
  ethernet_ifc_protocol_t ifc = StatusHistoryEthernetIfc(&status_history);
  auto stop_eth = fit::defer([drv] { drv->EthernetImplStop(); });
  ASSERT_OK(drv->EthernetImplStart(&ifc));
  ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(true));
  RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestRxEpAddr) == kExpectedRxPoolSize; });
  ASSERT_EQ(status_history, (std::vector<uint32_t>{0u, ETHERNET_STATUS_ONLINE}));

  // Parking all but the last buffer keeps the link online until rx_requests_in_flight_ hits 0.
  ASSERT_TRUE(CompleteBatch(kTestRxEpAddr,
                            std::vector<CompletionSpec>(kExpectedRxPoolSize - 1,
                                                        CompletionSpec::Status(ZX_ERR_BAD_STATE))));
  FlushDriverAndEnv(driver_test());
  EXPECT_EQ(QueuedCount(kTestRxEpAddr), 1u);
  EXPECT_EQ(status_history.size(), 2u);

  // Parking the final in-flight RX buffer exhausts RX and marks the link offline.
  ASSERT_TRUE(CompleteNext(kTestRxEpAddr, ZX_ERR_BAD_STATE));
  RunUntilEvent(driver_test(), [&] { return status_history.size() == 3u; });
  EXPECT_EQ(QueuedCount(kTestRxEpAddr), 0u);
  EXPECT_EQ(status_history, (std::vector<uint32_t>{0u, ETHERNET_STATUS_ONLINE, 0u}));

  // A subsequent online notification re-arms the full RX pool directly.
  ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(true));
  RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestRxEpAddr) == kExpectedRxPoolSize; });
  EXPECT_EQ(status_history,
            (std::vector<uint32_t>{0u, ETHERNET_STATUS_ONLINE, 0u, ETHERNET_STATUS_ONLINE}));

  // Exhausting RX while already offline does not emit a duplicate offline status.
  ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(false));
  const size_t offline_status_count = status_history.size();
  EXPECT_EQ(status_history.back(), 0u);
  ASSERT_TRUE(CompleteBatch(
      kTestRxEpAddr,
      std::vector<CompletionSpec>(kExpectedRxPoolSize, CompletionSpec::Status(ZX_ERR_BAD_STATE))));
  FlushDriverAndEnv(driver_test());
  EXPECT_EQ(QueuedCount(kTestRxEpAddr), 0u);
  EXPECT_EQ(status_history.size(), offline_status_count);

  // Exhausting RX with no Ethernet client attached safely flips online_ false.
  stop_eth.call();
  ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(true));
  RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestRxEpAddr) == kExpectedRxPoolSize; });
  ASSERT_TRUE(CompleteBatch(
      kTestRxEpAddr,
      std::vector<CompletionSpec>(kExpectedRxPoolSize, CompletionSpec::Status(ZX_ERR_BAD_STATE))));
  FlushDriverAndEnv(driver_test());
  EXPECT_EQ(QueuedCount(kTestRxEpAddr), 0u);

  const size_t detached_status_count = status_history.size();
  auto stop_eth_again = fit::defer([drv] { drv->EthernetImplStop(); });
  ASSERT_OK(drv->EthernetImplStart(&ifc));
  ASSERT_EQ(status_history.size(), detached_status_count + 1u);
  EXPECT_EQ(status_history.back(), 0u);

  ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(true));
  RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestRxEpAddr) == kExpectedRxPoolSize; });
  ASSERT_EQ(status_history.size(), detached_status_count + 2u);
  EXPECT_EQ(status_history.back(), ETHERNET_STATUS_ONLINE);
}

TEST_F(UsbCdcEcmDriverTest, NetworkConnectionBounceWithEmptyRxPoolBalancesRequeues) {
  constexpr size_t kExpectedRxPoolSize = usb_cdc_ecm::UsbCdcEcm::kMaxRxRequests;
  usb_cdc_ecm::UsbCdcEcm* drv = driver_test().driver();
  std::vector<uint32_t> status_history;
  ethernet_ifc_protocol_t ifc = StatusHistoryEthernetIfc(&status_history);
  auto stop_eth = fit::defer([drv] { drv->EthernetImplStop(); });
  ASSERT_OK(drv->EthernetImplStart(&ifc));

  ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(true));
  RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestRxEpAddr) == kExpectedRxPoolSize; });

  // Bounce offline -> online while every RX buffer is already in flight (rx_ep_ pool empty) and
  // verify rx_requests_in_flight_ stays balanced and StopDriver() completes cleanly.
  ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(false));
  ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(true));
  EXPECT_EQ(QueuedCount(kTestRxEpAddr), kExpectedRxPoolSize);
  EXPECT_EQ(status_history,
            (std::vector<uint32_t>{0u, ETHERNET_STATUS_ONLINE, 0u, ETHERNET_STATUS_ONLINE}));

  stop_eth.call();
  driver_started_ = false;
  ASSERT_OK(driver_test().StopDriver().status_value());
  EXPECT_EQ(QueuedCount(kTestRxEpAddr), 0u);
}

TEST_F(UsbCdcEcmDriverTest, WriteCompleteDrainsPendingTxOnRecoverableStatuses) {
  usb_cdc_ecm::UsbCdcEcm* drv = driver_test().driver();
  ethernet_info_t info = {};
  ASSERT_NO_FATAL_FAILURE(StartNoOpEthernet(drv, &info));

  const uint8_t payload[64] = {1, 2, 3, 4};
  TestTxFrame frame1, frame2;
  auto stop_eth = fit::defer([&] { drv->EthernetImplStop(); });

  auto verify_drains = [&](zx_status_t tx_status, size_t expected_resets, uint64_t expected_delay) {
    SCOPED_TRACE(zx_status_get_string(tx_status));
    ASSERT_NO_FATAL_FAILURE(
        QueueTestTxFrame(drv, info.netbuf_size, &frame1, payload, sizeof(payload)));
    ASSERT_NO_FATAL_FAILURE(
        QueueTestTxFrame(drv, info.netbuf_size, &frame2, payload, sizeof(payload)));
    ASSERT_TRUE(frame1.status.has_value());
    EXPECT_OK(frame1.status.value());
    EXPECT_FALSE(frame2.status.has_value());
    RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestTxEpAddr) == 1u; });

    const size_t actual = tx_status == ZX_OK ? sizeof(payload) : 0u;
    ASSERT_TRUE(CompleteNext(kTestTxEpAddr, tx_status, actual));
    RunUntilEvent(driver_test(),
                  [&] { return frame2.status.has_value() && QueuedCount(kTestTxEpAddr) == 1u; });
    EXPECT_EQ(ResetEndpointCount(kTestTxEpAddr), expected_resets);
    EXPECT_EQ(drv->tx_endpoint_delay_for_testing(), expected_delay);
    EXPECT_OK(frame2.status.value());

    ASSERT_TRUE(CompleteNext(kTestTxEpAddr, ZX_OK, sizeof(payload)));
    FlushDriverAndEnv(driver_test());
    EXPECT_EQ(QueuedCount(kTestTxEpAddr), 0u);
  };

  // Healthy ZX_OK drains pending_tx_queue_ without resetting the TX endpoint
  // or incrementing tx_endpoint_delay_.
  ASSERT_NO_FATAL_FAILURE(verify_drains(ZX_OK, /*expected_resets=*/0u, /*expected_delay=*/0u));

  // ZX_ERR_INVALID_ARGS from ResetEndpoint (non-stalled endpoint on xHCI) is treated as OK and
  // allows pending TX frames to continue draining on both IO_REFUSED and IO_INVALID.
  SetResetEndpointStatus(ZX_ERR_INVALID_ARGS);
  ASSERT_NO_FATAL_FAILURE(
      verify_drains(ZX_ERR_IO_REFUSED, /*expected_resets=*/1u, /*expected_delay=*/0u));
  ASSERT_NO_FATAL_FAILURE(
      verify_drains(ZX_ERR_IO_INVALID, /*expected_resets=*/2u, /*expected_delay=*/10u));
}

TEST_F(UsbCdcEcmDriverTest, WriteCompleteAbortsPendingTxOnTransientErrors) {
  usb_cdc_ecm::UsbCdcEcm* drv = driver_test().driver();
  ethernet_info_t info = {};
  ASSERT_NO_FATAL_FAILURE(StartNoOpEthernet(drv, &info));

  const uint8_t payload[64] = {1, 2, 3, 4};
  TestTxFrame frame1, frame2, frame2b, frame_empty, frame3;
  auto stop_eth = fit::defer([&] { drv->EthernetImplStop(); });

  // Unrecovered transient TX errors abort the entire queued backlog with
  // ZX_ERR_UNAVAILABLE without latching tx_aborted_, so later QueueTx() calls
  // still submit cleanly.
  for (zx_status_t transient_err :
       {ZX_ERR_IO, ZX_ERR_NO_MEMORY, ZX_ERR_TIMED_OUT, ZX_ERR_IO_MISSED_DEADLINE}) {
    SCOPED_TRACE(zx_status_get_string(transient_err));
    ASSERT_NO_FATAL_FAILURE(
        QueueTestTxFrame(drv, info.netbuf_size, &frame1, payload, sizeof(payload)));
    ASSERT_NO_FATAL_FAILURE(
        QueueTestTxFrame(drv, info.netbuf_size, &frame2, payload, sizeof(payload)));
    ASSERT_NO_FATAL_FAILURE(
        QueueTestTxFrame(drv, info.netbuf_size, &frame2b, payload, sizeof(payload)));
    ASSERT_TRUE(frame1.status.has_value());
    EXPECT_OK(frame1.status.value());
    EXPECT_FALSE(frame2.status.has_value());
    EXPECT_FALSE(frame2b.status.has_value());
    RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestTxEpAddr) == 1u; });

    ASSERT_TRUE(CompleteNext(kTestTxEpAddr, transient_err));
    RunUntilEvent(driver_test(),
                  [&] { return frame2.status.has_value() && frame2b.status.has_value(); });
    FlushDriverAndEnv(driver_test());

    EXPECT_EQ(ResetEndpointCount(kTestTxEpAddr), 0u);
    EXPECT_EQ(drv->tx_endpoint_delay_for_testing(), 0u);
    ASSERT_TRUE(frame2.status.has_value());
    EXPECT_STATUS(frame2.status.value(), ZX_ERR_UNAVAILABLE);
    ASSERT_TRUE(frame2b.status.has_value());
    EXPECT_STATUS(frame2b.status.value(), ZX_ERR_UNAVAILABLE);
    EXPECT_EQ(QueuedCount(kTestTxEpAddr), 0u);

    // A transient error with an empty pending queue leaves tx_aborted_ clear.
    ASSERT_NO_FATAL_FAILURE(
        QueueTestTxFrame(drv, info.netbuf_size, &frame_empty, payload, sizeof(payload)));
    ASSERT_TRUE(frame_empty.status.has_value());
    EXPECT_OK(frame_empty.status.value());
    RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestTxEpAddr) == 1u; });
    ASSERT_TRUE(CompleteNext(kTestTxEpAddr, transient_err));
    FlushDriverAndEnv(driver_test());
    EXPECT_EQ(ResetEndpointCount(kTestTxEpAddr), 0u);
    EXPECT_EQ(drv->tx_endpoint_delay_for_testing(), 0u);
    EXPECT_EQ(QueuedCount(kTestTxEpAddr), 0u);

    // Subsequent EthernetImplQueueTx() calls still succeed.
    ASSERT_NO_FATAL_FAILURE(
        QueueTestTxFrame(drv, info.netbuf_size, &frame3, payload, sizeof(payload)));
    ASSERT_TRUE(frame3.status.has_value());
    EXPECT_OK(frame3.status.value());
    RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestTxEpAddr) == 1u; });
    ASSERT_TRUE(CompleteNext(kTestTxEpAddr, ZX_OK, sizeof(payload)));
    FlushDriverAndEnv(driver_test());
    EXPECT_EQ(QueuedCount(kTestTxEpAddr), 0u);
  }
}

TEST_F(UsbCdcEcmDriverTest, WriteCompleteTransientAbortAllowsReentrantQueueTx) {
  usb_cdc_ecm::UsbCdcEcm* drv = driver_test().driver();
  ethernet_info_t info = {};
  ASSERT_NO_FATAL_FAILURE(StartNoOpEthernet(drv, &info));

  const uint8_t payload[64] = {5, 6, 7, 8};
  TestTxFrame frame1, frame2, frame2b, frame_reentrant;
  struct ReentrantCtx {
    usb_cdc_ecm::UsbCdcEcm* drv;
    size_t netbuf_size;
    const uint8_t* payload;
    size_t payload_len;
    TestTxFrame* frame2;
    TestTxFrame* frame_reentrant;
  } ctx = {
      .drv = drv,
      .netbuf_size = info.netbuf_size,
      .payload = payload,
      .payload_len = sizeof(payload),
      .frame2 = &frame2,
      .frame_reentrant = &frame_reentrant,
  };
  auto stop_eth = fit::defer([&] { drv->EthernetImplStop(); });
  auto reentrant_cb = [](void* cookie, zx_status_t status, ethernet_netbuf_t*) {
    auto* c = static_cast<ReentrantCtx*>(cookie);
    c->frame2->status = status;
    QueueTestTxFrame(c->drv, c->netbuf_size, c->frame_reentrant, c->payload, c->payload_len);
  };

  ASSERT_NO_FATAL_FAILURE(
      QueueTestTxFrame(drv, info.netbuf_size, &frame1, payload, sizeof(payload)));
  ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(drv, info.netbuf_size, &frame2, payload, sizeof(payload),
                                           reentrant_cb, &ctx));
  ASSERT_NO_FATAL_FAILURE(
      QueueTestTxFrame(drv, info.netbuf_size, &frame2b, payload, sizeof(payload)));
  ASSERT_TRUE(frame1.status.has_value());
  EXPECT_OK(frame1.status.value());
  EXPECT_FALSE(frame2.status.has_value());
  EXPECT_FALSE(frame2b.status.has_value());
  RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestTxEpAddr) == 1u; });

  ASSERT_TRUE(CompleteNext(kTestTxEpAddr, ZX_ERR_IO));
  RunUntilEvent(driver_test(), [&] {
    return frame2.status.has_value() && frame2b.status.has_value() &&
           frame_reentrant.status.has_value() && QueuedCount(kTestTxEpAddr) == 1u;
  });

  EXPECT_EQ(ResetEndpointCount(kTestTxEpAddr), 0u);
  EXPECT_EQ(drv->tx_endpoint_delay_for_testing(), 0u);
  ASSERT_TRUE(frame2.status.has_value());
  EXPECT_STATUS(frame2.status.value(), ZX_ERR_UNAVAILABLE);
  ASSERT_TRUE(frame2b.status.has_value());
  EXPECT_STATUS(frame2b.status.value(), ZX_ERR_UNAVAILABLE);
  ASSERT_TRUE(frame_reentrant.status.has_value());
  EXPECT_OK(frame_reentrant.status.value());
  ASSERT_TRUE(CompleteNext(kTestTxEpAddr, ZX_OK, sizeof(payload)));
  FlushDriverAndEnv(driver_test());
  EXPECT_EQ(QueuedCount(kTestTxEpAddr), 0u);
}

TEST_F(UsbCdcEcmDriverTest, WriteCompleteTransientAbortBlocksEthernetImplStop) {
  usb_cdc_ecm::UsbCdcEcm* drv = driver_test().driver();
  ethernet_info_t info = {};
  ASSERT_NO_FATAL_FAILURE(StartNoOpEthernet(drv, &info));

  const uint8_t payload[64] = {9, 10, 11, 12};
  TestTxFrame frame1, frame2, frame2b, probe;
  struct StopWaitCtx {
    usb_cdc_ecm::UsbCdcEcm* drv;
    size_t netbuf_size;
    const uint8_t* payload;
    size_t payload_len;
    TestTxFrame* frame2;
    TestTxFrame* probe;
    bool armed{false};
    bool stop_entered{false};
    bool stop_done_in_cb{true};
    zx_status_t start_status{ZX_ERR_INTERNAL};
    std::atomic<bool> stop_done{false};
    sync_completion_t stop_finished;
    std::thread stop_thread;
  } ctx = {
      .drv = drv,
      .netbuf_size = info.netbuf_size,
      .payload = payload,
      .payload_len = sizeof(payload),
      .frame2 = &frame2,
      .probe = &probe,
  };
  // Declare join_stop_thread before stop_eth so it unwinds after stop_eth.
  auto join_stop_thread = fit::defer([&] {
    if (ctx.stop_thread.joinable()) {
      ctx.stop_thread.join();
    }
  });
  auto stop_eth = fit::defer([&] {
    ctx.armed = false;
    drv->EthernetImplStop();
  });

  auto blocking_abort_cb = [](void* cookie, zx_status_t status, ethernet_netbuf_t*) {
    auto* c = static_cast<StopWaitCtx*>(cookie);
    c->frame2->status = status;
    if (!c->armed) {
      return;
    }
    c->stop_thread = std::thread([c] {
      c->drv->EthernetImplStop();
      c->stop_done.store(true, std::memory_order_release);
      sync_completion_signal(&c->stop_finished);
    });

    // Wait until EthernetImplStop() clears ethernet_ifc_.ops (using
    // EthernetImplStart(), which only takes ethernet_mutex_, to avoid queuing
    // traffic while tx_aborted_ is false), then submit one probe frame to
    // acquire/release mutex_ after Stop enters Wait(&mutex_).
    ethernet_ifc_protocol_t ifc = NoOpEthernetIfc();
    zx_status_t start_status = ZX_ERR_ALREADY_BOUND;
    while ((start_status = c->drv->EthernetImplStart(&ifc)) == ZX_ERR_ALREADY_BOUND) {
      std::this_thread::yield();
    }
    c->start_status = start_status;
    if (start_status != ZX_OK) {
      return;
    }
    QueueTestTxFrame(c->drv, c->netbuf_size, c->probe, c->payload, c->payload_len);
    for (int i = 0; i < 64 && !c->stop_done.load(std::memory_order_acquire); ++i) {
      std::this_thread::yield();
    }
    c->stop_entered = true;
    c->stop_done_in_cb = c->stop_done.load(std::memory_order_acquire);
  };

  ASSERT_NO_FATAL_FAILURE(
      QueueTestTxFrame(drv, info.netbuf_size, &frame1, payload, sizeof(payload)));
  ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(drv, info.netbuf_size, &frame2, payload, sizeof(payload),
                                           blocking_abort_cb, &ctx));
  ASSERT_NO_FATAL_FAILURE(
      QueueTestTxFrame(drv, info.netbuf_size, &frame2b, payload, sizeof(payload)));
  ASSERT_TRUE(frame1.status.has_value());
  EXPECT_OK(frame1.status.value());
  EXPECT_FALSE(frame2.status.has_value());
  EXPECT_FALSE(frame2b.status.has_value());
  RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestTxEpAddr) == 1u; });

  ctx.armed = true;
  ASSERT_TRUE(CompleteNext(kTestTxEpAddr, ZX_ERR_IO));
  RunUntilEvent(driver_test(),
                [&] { return frame2.status.has_value() && frame2b.status.has_value(); });

  ASSERT_TRUE(ctx.stop_thread.joinable());
  ASSERT_OK(sync_completion_wait(&ctx.stop_finished, ZX_TIME_INFINITE));
  ctx.stop_thread.join();

  EXPECT_OK(ctx.start_status);
  EXPECT_TRUE(ctx.stop_entered);
  EXPECT_FALSE(ctx.stop_done_in_cb);
  EXPECT_TRUE(ctx.stop_done.load(std::memory_order_acquire));
  ASSERT_TRUE(frame2.status.has_value());
  EXPECT_STATUS(frame2.status.value(), ZX_ERR_UNAVAILABLE);
  ASSERT_TRUE(frame2b.status.has_value());
  EXPECT_STATUS(frame2b.status.value(), ZX_ERR_UNAVAILABLE);
  ASSERT_TRUE(probe.status.has_value());
  ASSERT_OK(probe.status.value());
  RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestTxEpAddr) == 1u; });
  ASSERT_TRUE(CompleteNext(kTestTxEpAddr, ZX_OK, sizeof(payload)));
  FlushDriverAndEnv(driver_test());
  EXPECT_EQ(QueuedCount(kTestTxEpAddr), 0u);
}

// Compact RAII harness for isolated TX lifecycle tests using ForegroundDriverTest; tears down
// Ethernet, stops the driver, and clears fake callbacks.
struct TxTestHarness {
  DriverTest driver_test;
  FakeUsbFidlServer* fidl_server = nullptr;
  usb_cdc_ecm::UsbCdcEcm* driver_ptr = nullptr;
  ethernet_info_t info = {};
  bool driver_started = false;
  bool eth_started = false;

  explicit TxTestHarness(std::optional<uint16_t> mtu = 1500) {
    driver_test.RunInEnvironmentTypeContext([this, mtu](UsbCdcEcmTestEnvironment& env) {
      fidl_server = &env.usb_fidl_server();
      if (mtu.has_value()) {
        fidl_server->set_descriptors(BuildValidCdcEcmDescriptors(*mtu));
      }
    });
  }

  ~TxTestHarness() {
    if (driver_started) {
      if (eth_started) {
        eth_started = false;
        driver_test.driver()->EthernetImplStop();
      }
      driver_started = false;
      driver_ptr = nullptr;
      EXPECT_OK(driver_test.StopDriver().status_value());
    }
    ClearResetHook();
    ClearCancelHook();
  }

  void Start() {
    ASSERT_OK(driver_test.StartDriver().status_value());
    driver_started = true;
    driver_ptr = driver_test.driver();
    RunUntilEvent(driver_test, [&] { return GetQueuedCount(driver_test, kTestIntEpAddr) == 1u; });
    ASSERT_NO_FATAL_FAILURE(StartNoOpEthernet(drv(), &info));
    eth_started = true;
  }

  void StopDriver() {
    if (eth_started) {
      eth_started = false;
      drv()->EthernetImplStop();
    }
    if (driver_started) {
      driver_started = false;
      // Keep driver_ptr intact until ~TxTestHarness() because ForegroundDriverTest retains the
      // stopped driver instance until destruction, allowing post-Stop() state assertions.
      ASSERT_OK(driver_test.StopDriver().status_value());
    }
  }

  // Returns the cached driver pointer so hooks running on the environment dispatcher (such as
  // on_reset_endpoint) can invoke thread-safe EthernetImplQueueTx() without tripping
  // ForegroundDriverTest::driver()'s foreground-dispatcher assertion.
  usb_cdc_ecm::UsbCdcEcm* drv() const { return driver_ptr; }

  // Directly reads thread-safe endpoint state so hooks running on the environment dispatcher
  // (such as on_reset_endpoint) do not self-deadlock on RunInEnvironmentTypeContext().
  size_t QueuedTx() const { return fidl_server->Endpoint(kTestTxEpAddr).QueuedCount(); }

  size_t ResetTxCount() const { return fidl_server->ResetEndpointCount(kTestTxEpAddr); }

  bool CompleteNextTx(zx_status_t status, size_t actual = 0) {
    bool ok = false;
    driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      ok = env.usb_fidl_server().Endpoint(kTestTxEpAddr).CompleteNext(status, actual);
    });
    return ok;
  }

  bool CompleteTxBatch(const std::vector<CompletionSpec>& specs) {
    bool ok = false;
    driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      ok = env.usb_fidl_server().Endpoint(kTestTxEpAddr).CompleteBatch(specs);
    });
    return ok;
  }

  zx::result<std::vector<uint8_t>> ReadFrontTxData() {
    zx::result<std::vector<uint8_t>> res = zx::error(ZX_ERR_BAD_STATE);
    driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      res = env.usb_fidl_server().Endpoint(kTestTxEpAddr).ReadFrontData();
    });
    return res;
  }

  zx::result<std::vector<std::vector<uint8_t>>> ReadAllQueuedTxData() {
    zx::result<std::vector<std::vector<uint8_t>>> res = zx::error(ZX_ERR_BAD_STATE);
    driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      res = env.usb_fidl_server().Endpoint(kTestTxEpAddr).ReadAllQueuedData();
    });
    return res;
  }

  void SetResetEndpointStatus(zx_status_t status) {
    driver_test.RunInEnvironmentTypeContext([status](UsbCdcEcmTestEnvironment& env) {
      env.usb_fidl_server().set_reset_endpoint_status(status);
    });
  }

  void SetOnResetEndpoint(std::function<void(uint8_t)> cb) {
    driver_test.RunInEnvironmentTypeContext(
        [cb = std::move(cb)](UsbCdcEcmTestEnvironment& env) mutable {
          env.usb_fidl_server().set_on_reset_endpoint(std::move(cb));
        });
  }

  void SetOnCancelAllTx(std::function<void(FakeCdcEndpoint&)> cb) {
    driver_test.RunInEnvironmentTypeContext(
        [cb = std::move(cb)](UsbCdcEcmTestEnvironment& env) mutable {
          env.usb_fidl_server().Endpoint(kTestTxEpAddr).SetOnCancelAll(std::move(cb));
        });
  }

  void ClearResetHook() { SetOnResetEndpoint(nullptr); }
  void ClearCancelHook() { SetOnCancelAllTx(nullptr); }
};

TEST(UsbCdcEcmStartTest, WriteCompleteQueuesReentrantTxDuringEndpointReset) {
  const std::vector<uint8_t> payload = {0x11, 0x22, 0x33, 0x44, 0x55, 0x66};
  TestTxFrame frame1, frame2;
  bool reset_cb_ran = false;
  bool queued_while_resetting = false;

  TxTestHarness harness;
  ASSERT_NO_FATAL_FAILURE(harness.Start());

  ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &frame1,
                                           payload.data(), payload.size()));
  ASSERT_TRUE(frame1.status.has_value());
  EXPECT_OK(frame1.status.value());
  RunUntilEvent(harness.driver_test, [&] { return harness.QueuedTx() == 1u; });

  // During ResetTxEndpoint() (invoked synchronously on the foreground dispatcher while
  // tx_reset_in_progress_ == true), an off-dispatcher EthernetImplQueueTx call must enqueue onto
  // pending_tx_queue_ and drain once the reset succeeds.
  usb_cdc_ecm::UsbCdcEcm* const drv = harness.drv();
  harness.SetOnResetEndpoint([&](uint8_t ep_addr) {
    if (ep_addr != kTestTxEpAddr) {
      return;
    }
    reset_cb_ran = true;
    std::thread off_dispatcher_tx([&] {
      QueueTestTxFrame(drv, harness.info.netbuf_size, &frame2, payload.data(), payload.size());
    });
    off_dispatcher_tx.join();
    queued_while_resetting = !frame2.status.has_value() && harness.QueuedTx() == 0u;
  });

  ASSERT_TRUE(harness.CompleteNextTx(ZX_ERR_IO_REFUSED));
  RunUntilEvent(harness.driver_test,
                [&] { return frame2.status.has_value() && harness.QueuedTx() == 1u; });
  harness.ClearResetHook();

  EXPECT_TRUE(reset_cb_ran);
  EXPECT_TRUE(queued_while_resetting);
  EXPECT_EQ(harness.ResetTxCount(), 1u);
  ASSERT_TRUE(frame2.status.has_value());
  EXPECT_OK(frame2.status.value());

  zx::result<std::vector<uint8_t>> drained_bytes = harness.ReadFrontTxData();
  ASSERT_OK(drained_bytes.status_value());
  EXPECT_EQ(*drained_bytes, payload);

  ASSERT_TRUE(harness.CompleteNextTx(ZX_OK, payload.size()));
  FlushDriverAndEnv(harness.driver_test);
  EXPECT_EQ(harness.QueuedTx(), 0u);

  ASSERT_NO_FATAL_FAILURE(harness.StopDriver());
}

TEST(UsbCdcEcmStartTest, WriteCompleteBatchCoalescesResetsAndHonorsTerminalError) {
  const uint8_t payload[64] = {1, 2, 3, 4};

  // Subcase 1: Batched [IO_INVALID, IO_REFUSED] performs exactly 1 reset, increments delay once,
  // and drains TX frames queued during the reset.
  {
    SCOPED_TRACE("batched [IO_INVALID, IO_REFUSED]");
    TestTxFrame frame1, frame2, frame_queued;
    bool queued_while_resetting = false;

    TxTestHarness harness(/*mtu=*/1500);
    ASSERT_NO_FATAL_FAILURE(harness.Start());

    ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &frame1,
                                             payload, sizeof(payload)));
    ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &frame2,
                                             payload, sizeof(payload)));
    RunUntilEvent(harness.driver_test, [&] { return harness.QueuedTx() == 2u; });

    harness.SetOnResetEndpoint([&](uint8_t ep_addr) {
      if (ep_addr != kTestTxEpAddr) {
        return;
      }
      QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &frame_queued, payload,
                       sizeof(payload));
      queued_while_resetting = !frame_queued.status.has_value() && harness.QueuedTx() == 0u;
    });

    ASSERT_TRUE(harness.CompleteTxBatch({
        CompletionSpec::Status(ZX_ERR_IO_INVALID),
        CompletionSpec::Status(ZX_ERR_IO_REFUSED),
    }));
    RunUntilEvent(harness.driver_test,
                  [&] { return frame_queued.status.has_value() && harness.QueuedTx() == 1u; });
    harness.ClearResetHook();

    EXPECT_TRUE(queued_while_resetting);
    EXPECT_EQ(harness.ResetTxCount(), 1u);
    EXPECT_EQ(harness.drv()->tx_endpoint_delay_for_testing(), 10u);
    ASSERT_TRUE(frame_queued.status.has_value());
    EXPECT_OK(frame_queued.status.value());

    ASSERT_TRUE(harness.CompleteNextTx(ZX_OK, sizeof(payload)));
    FlushDriverAndEnv(harness.driver_test);
    ASSERT_NO_FATAL_FAILURE(harness.StopDriver());
  }

  // Subcase 2: Batched [IO_INVALID, IO_NOT_PRESENT] latches tx_aborted_ without calling
  // ResetTxEndpoint or incrementing delay, and aborts pending + subsequent TX with
  // ZX_ERR_UNAVAILABLE.
  {
    SCOPED_TRACE("batched [IO_INVALID, IO_NOT_PRESENT]");
    // At mtu == 1500, tx_ep_ holds 32768 / 1500 == 21 requests; queue 21 to fill the pool plus 1
    // pending frame.
    constexpr size_t kTxPoolSize = 32768 / 1500;
    std::vector<TestTxFrame> in_flight_frames(kTxPoolSize);
    TestTxFrame frame_pending, frame_after;

    TxTestHarness harness(/*mtu=*/1500);
    ASSERT_NO_FATAL_FAILURE(harness.Start());

    for (TestTxFrame& frame : in_flight_frames) {
      ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &frame,
                                               payload, sizeof(payload)));
      ASSERT_TRUE(frame.status.has_value());
      EXPECT_OK(frame.status.value());
    }
    ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(harness.drv(), harness.info.netbuf_size,
                                             &frame_pending, payload, sizeof(payload)));
    EXPECT_FALSE(frame_pending.status.has_value());
    RunUntilEvent(harness.driver_test, [&] { return harness.QueuedTx() == kTxPoolSize; });

    ASSERT_TRUE(harness.CompleteTxBatch({
        CompletionSpec::Status(ZX_ERR_IO_INVALID),
        CompletionSpec::Status(ZX_ERR_IO_NOT_PRESENT),
    }));
    RunUntilEvent(harness.driver_test, [&] { return frame_pending.status.has_value(); });

    EXPECT_EQ(harness.ResetTxCount(), 0u);
    EXPECT_EQ(harness.drv()->tx_endpoint_delay_for_testing(), 0u);
    ASSERT_TRUE(frame_pending.status.has_value());
    EXPECT_STATUS(frame_pending.status.value(), ZX_ERR_UNAVAILABLE);

    ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &frame_after,
                                             payload, sizeof(payload)));
    ASSERT_TRUE(frame_after.status.has_value());
    EXPECT_STATUS(frame_after.status.value(), ZX_ERR_UNAVAILABLE);

    ASSERT_NO_FATAL_FAILURE(harness.StopDriver());
  }
}

// kMaxTxBufferSize (32768) / 1500 == 21 requests.
constexpr size_t kMtu1500TxPoolSize = 32768 / 1500;

// Fills the 21-slot TX pool at mtu == 1500 and queues each entry in
// |pending_frames| into pending_tx_queue_. Callers must wrap in
// ASSERT_NO_FATAL_FAILURE.
void FillTxPoolAndQueuePending(TxTestHarness& harness, const uint8_t* payload, size_t payload_len,
                               std::vector<TestTxFrame>* in_flight_frames,
                               std::initializer_list<TestTxFrame*> pending_frames) {
  ASSERT_EQ(harness.info.mtu, 1500u);
  in_flight_frames->resize(kMtu1500TxPoolSize);
  for (TestTxFrame& frame : *in_flight_frames) {
    ASSERT_NO_FATAL_FAILURE(
        QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &frame, payload, payload_len));
    ASSERT_TRUE(frame.status.has_value());
    EXPECT_OK(frame.status.value());
  }
  for (TestTxFrame* pending : pending_frames) {
    ASSERT_NO_FATAL_FAILURE(
        QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, pending, payload, payload_len));
    EXPECT_FALSE(pending->status.has_value());
  }
  RunUntilEvent(harness.driver_test, [&] { return harness.QueuedTx() == kMtu1500TxPoolSize; });
}

TEST(UsbCdcEcmStartTest, WriteCompleteBatchTransientWithOkAbortsPendingTx) {
  const uint8_t payload[64] = {1, 2, 3, 4};
  for (const auto& [first, second] : {
           std::pair{ZX_ERR_IO, ZX_OK},
           std::pair{ZX_OK, ZX_ERR_NO_MEMORY},
       }) {
    SCOPED_TRACE(std::string(zx_status_get_string(first)) + ", " + zx_status_get_string(second));
    std::vector<TestTxFrame> in_flight_frames;
    TestTxFrame frame_pending, frame_pending2, frame_after;

    TxTestHarness harness(/*mtu=*/1500);
    ASSERT_NO_FATAL_FAILURE(harness.Start());
    ASSERT_NO_FATAL_FAILURE(FillTxPoolAndQueuePending(
        harness, payload, sizeof(payload), &in_flight_frames, {&frame_pending, &frame_pending2}));

    ASSERT_TRUE(harness.CompleteTxBatch({
        CompletionSpec::Status(first),
        CompletionSpec::Status(second),
    }));
    RunUntilEvent(harness.driver_test, [&] {
      return frame_pending.status.has_value() && frame_pending2.status.has_value();
    });
    FlushDriverAndEnv(harness.driver_test);

    EXPECT_EQ(harness.ResetTxCount(), 0u);
    EXPECT_EQ(harness.drv()->tx_endpoint_delay_for_testing(), 0u);
    ASSERT_TRUE(frame_pending.status.has_value());
    EXPECT_STATUS(frame_pending.status.value(), ZX_ERR_UNAVAILABLE);
    ASSERT_TRUE(frame_pending2.status.has_value());
    EXPECT_STATUS(frame_pending2.status.value(), ZX_ERR_UNAVAILABLE);
    EXPECT_EQ(harness.QueuedTx(), kMtu1500TxPoolSize - 2u);

    ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &frame_after,
                                             payload, sizeof(payload)));
    ASSERT_TRUE(frame_after.status.has_value());
    EXPECT_OK(frame_after.status.value());
    RunUntilEvent(harness.driver_test,
                  [&] { return harness.QueuedTx() == kMtu1500TxPoolSize - 1u; });

    ASSERT_NO_FATAL_FAILURE(harness.StopDriver());
  }
}

TEST(UsbCdcEcmStartTest, WriteCompleteBatchTransientWithResetAbortsPriorPendingTx) {
  struct MixedResetCase {
    zx_status_t reset_err;
    zx_status_t transient_err;
    zx_status_t reset_status;
    uint64_t expected_delay;
    bool expect_recovered;
  };
  const uint8_t payload[64] = {1, 2, 3, 4};
  for (const MixedResetCase& tc : {
           MixedResetCase{
               .reset_err = ZX_ERR_IO_REFUSED,
               .transient_err = ZX_ERR_IO,
               .reset_status = ZX_OK,
               .expected_delay = 0u,
               .expect_recovered = true,
           },
           MixedResetCase{
               .reset_err = ZX_ERR_IO_REFUSED,
               .transient_err = ZX_ERR_IO,
               .reset_status = ZX_ERR_INVALID_ARGS,
               .expected_delay = 0u,
               .expect_recovered = true,
           },
           MixedResetCase{
               .reset_err = ZX_ERR_IO_INVALID,
               .transient_err = ZX_ERR_NO_MEMORY,
               .reset_status = ZX_OK,
               .expected_delay = 10u,
               .expect_recovered = true,
           },
           MixedResetCase{
               .reset_err = ZX_ERR_IO_INVALID,
               .transient_err = ZX_ERR_NO_MEMORY,
               .reset_status = ZX_ERR_INVALID_ARGS,
               .expected_delay = 10u,
               .expect_recovered = true,
           },
           MixedResetCase{
               .reset_err = ZX_ERR_IO_REFUSED,
               .transient_err = ZX_ERR_IO,
               .reset_status = ZX_ERR_IO,
               .expected_delay = 0u,
               .expect_recovered = false,
           },
           MixedResetCase{
               .reset_err = ZX_ERR_IO_INVALID,
               .transient_err = ZX_ERR_NO_MEMORY,
               .reset_status = ZX_ERR_IO,
               .expected_delay = 10u,
               .expect_recovered = false,
           },
       }) {
    for (bool transient_first : {false, true}) {
      const zx_status_t first = transient_first ? tc.transient_err : tc.reset_err;
      const zx_status_t second = transient_first ? tc.reset_err : tc.transient_err;
      SCOPED_TRACE(std::string(zx_status_get_string(first)) + " + " + zx_status_get_string(second) +
                   " / reset " + zx_status_get_string(tc.reset_status));
      std::vector<TestTxFrame> in_flight_frames;
      TestTxFrame frame_before, frame_before2, frame_reentrant, frame_during, frame_after;
      bool reentrant_held_during_abort = false;
      bool prior_aborted_before_reset = false;
      bool queued_while_resetting = false;
      struct ReentrantCtx {
        usb_cdc_ecm::UsbCdcEcm* drv;
        size_t netbuf_size;
        const uint8_t* payload;
        size_t payload_len;
        TestTxFrame* frame_before;
        TestTxFrame* frame_reentrant;
        bool* reentrant_held_during_abort;
      } ctx = {
          .drv = nullptr,
          .netbuf_size = 0,
          .payload = payload,
          .payload_len = sizeof(payload),
          .frame_before = &frame_before,
          .frame_reentrant = &frame_reentrant,
          .reentrant_held_during_abort = &reentrant_held_during_abort,
      };

      TxTestHarness harness(/*mtu=*/1500);
      ASSERT_NO_FATAL_FAILURE(harness.Start());
      ctx.drv = harness.drv();
      ctx.netbuf_size = harness.info.netbuf_size;
      harness.SetResetEndpointStatus(tc.reset_status);

      ASSERT_NO_FATAL_FAILURE(
          FillTxPoolAndQueuePending(harness, payload, sizeof(payload), &in_flight_frames, {}));
      auto reentrant_cb = [](void* cookie, zx_status_t status, ethernet_netbuf_t*) {
        auto* c = static_cast<ReentrantCtx*>(cookie);
        c->frame_before->status = status;
        QueueTestTxFrame(c->drv, c->netbuf_size, c->frame_reentrant, c->payload, c->payload_len);
        *c->reentrant_held_during_abort = !c->frame_reentrant->status.has_value();
      };
      ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(harness.drv(), harness.info.netbuf_size,
                                               &frame_before, payload, sizeof(payload),
                                               reentrant_cb, &ctx));
      ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(harness.drv(), harness.info.netbuf_size,
                                               &frame_before2, payload, sizeof(payload)));
      EXPECT_FALSE(frame_before.status.has_value());
      EXPECT_FALSE(frame_before2.status.has_value());

      harness.SetOnResetEndpoint([&](uint8_t ep_addr) {
        if (ep_addr != kTestTxEpAddr) {
          return;
        }
        prior_aborted_before_reset = frame_before.status.has_value() &&
                                     frame_before.status.value() == ZX_ERR_UNAVAILABLE &&
                                     frame_before2.status.has_value() &&
                                     frame_before2.status.value() == ZX_ERR_UNAVAILABLE &&
                                     !frame_reentrant.status.has_value();
        QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &frame_during, payload,
                         sizeof(payload));
        queued_while_resetting = !frame_during.status.has_value();
      });

      ASSERT_TRUE(harness.CompleteTxBatch({
          CompletionSpec::Status(first),
          CompletionSpec::Status(second),
      }));
      RunUntilEvent(harness.driver_test, [&] {
        return frame_reentrant.status.has_value() && frame_during.status.has_value();
      });
      FlushDriverAndEnv(harness.driver_test);
      harness.ClearResetHook();

      EXPECT_TRUE(reentrant_held_during_abort);
      EXPECT_TRUE(prior_aborted_before_reset);
      EXPECT_TRUE(queued_while_resetting);
      EXPECT_EQ(harness.ResetTxCount(), 1u);
      EXPECT_EQ(harness.drv()->tx_endpoint_delay_for_testing(), tc.expected_delay);

      ASSERT_TRUE(frame_reentrant.status.has_value());
      ASSERT_TRUE(frame_during.status.has_value());
      if (tc.expect_recovered) {
        ASSERT_OK(frame_reentrant.status.value());
        ASSERT_OK(frame_during.status.value());
        RunUntilEvent(harness.driver_test,
                      [&] { return harness.QueuedTx() == kMtu1500TxPoolSize; });
        ASSERT_TRUE(harness.CompleteNextTx(ZX_OK, sizeof(payload)));
        FlushDriverAndEnv(harness.driver_test);
        ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(harness.drv(), harness.info.netbuf_size,
                                                 &frame_after, payload, sizeof(payload)));
        ASSERT_TRUE(frame_after.status.has_value());
        EXPECT_OK(frame_after.status.value());
        RunUntilEvent(harness.driver_test,
                      [&] { return harness.QueuedTx() == kMtu1500TxPoolSize; });
      } else {
        EXPECT_STATUS(frame_reentrant.status.value(), ZX_ERR_UNAVAILABLE);
        EXPECT_STATUS(frame_during.status.value(), ZX_ERR_UNAVAILABLE);
        EXPECT_EQ(harness.QueuedTx(), kMtu1500TxPoolSize - 2u);
        ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(harness.drv(), harness.info.netbuf_size,
                                                 &frame_after, payload, sizeof(payload)));
        ASSERT_TRUE(frame_after.status.has_value());
        EXPECT_STATUS(frame_after.status.value(), ZX_ERR_UNAVAILABLE);
        EXPECT_EQ(harness.QueuedTx(), kMtu1500TxPoolSize - 2u);
      }

      ASSERT_NO_FATAL_FAILURE(harness.StopDriver());
    }
  }
}

TEST(UsbCdcEcmStartTest, WriteCompleteBatchTransientWithTerminalLatchesAbort) {
  const uint8_t payload[64] = {1, 2, 3, 4};
  for (const auto& [first, second] : {
           std::pair{ZX_ERR_IO, ZX_ERR_IO_NOT_PRESENT},
           std::pair{ZX_ERR_IO_NOT_PRESENT, ZX_ERR_IO},
           std::pair{ZX_ERR_NO_MEMORY, ZX_ERR_INVALID_ARGS},
           std::pair{ZX_ERR_INVALID_ARGS, ZX_ERR_NO_MEMORY},
       }) {
    SCOPED_TRACE(std::string(zx_status_get_string(first)) + ", " + zx_status_get_string(second));
    std::vector<TestTxFrame> in_flight_frames;
    TestTxFrame frame_pending, frame_after;

    TxTestHarness harness(/*mtu=*/1500);
    ASSERT_NO_FATAL_FAILURE(harness.Start());
    ASSERT_NO_FATAL_FAILURE(FillTxPoolAndQueuePending(harness, payload, sizeof(payload),
                                                      &in_flight_frames, {&frame_pending}));

    ASSERT_TRUE(harness.CompleteTxBatch({
        CompletionSpec::Status(first),
        CompletionSpec::Status(second),
    }));
    RunUntilEvent(harness.driver_test, [&] { return frame_pending.status.has_value(); });
    FlushDriverAndEnv(harness.driver_test);

    EXPECT_EQ(harness.ResetTxCount(), 0u);
    EXPECT_EQ(harness.drv()->tx_endpoint_delay_for_testing(), 0u);
    ASSERT_TRUE(frame_pending.status.has_value());
    EXPECT_STATUS(frame_pending.status.value(), ZX_ERR_UNAVAILABLE);
    EXPECT_EQ(harness.QueuedTx(), kMtu1500TxPoolSize - 2u);

    ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &frame_after,
                                             payload, sizeof(payload)));
    ASSERT_TRUE(frame_after.status.has_value());
    EXPECT_STATUS(frame_after.status.value(), ZX_ERR_UNAVAILABLE);
    EXPECT_EQ(harness.QueuedTx(), kMtu1500TxPoolSize - 2u);

    ASSERT_NO_FATAL_FAILURE(harness.StopDriver());
  }
}

TEST(UsbCdcEcmStartTest, WriteCompleteSkipsResetAndDelayAfterStop) {
  const uint8_t payload[64] = {1, 2, 3, 4};

  // 1. After an unexpected unbind on another endpoint latches endpoints_unbound_ and tx_aborted_,
  // an incoming TX WriteComplete() batch with retryable errors must skip ResetTxEndpoint() and
  // delay while keeping tx_ep_ bound without sending new transfers.
  {
    TestTxFrame frame1, frame2;
    TxTestHarness harness(/*mtu=*/1500);
    ASSERT_NO_FATAL_FAILURE(harness.Start());

    ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &frame1,
                                             payload, sizeof(payload)));
    ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &frame2,
                                             payload, sizeof(payload)));
    RunUntilEvent(harness.driver_test, [&] { return harness.QueuedTx() == 2u; });

    harness.driver_test.RunInEnvironmentTypeContext([](UsbCdcEcmTestEnvironment& env) {
      env.usb_fidl_server().Endpoint(kTestRxEpAddr).Disconnect(ZX_ERR_PEER_CLOSED);
    });
    RunUntilEvent(harness.driver_test,
                  [&] { return GetUnbindCount(harness.driver_test, kTestRxEpAddr) == 1u; });
    FlushDriverAndEnv(harness.driver_test);

    ASSERT_TRUE(harness.CompleteTxBatch({
        CompletionSpec::Status(ZX_ERR_IO_REFUSED),
        CompletionSpec::Status(ZX_ERR_IO_INVALID),
    }));
    FlushDriverAndEnv(harness.driver_test);
    EXPECT_EQ(GetUnbindCount(harness.driver_test, kTestTxEpAddr), 0u);
    EXPECT_EQ(harness.QueuedTx(), 0u);
    EXPECT_EQ(harness.ResetTxCount(), 0u);
    EXPECT_EQ(harness.drv()->tx_endpoint_delay_for_testing(), 0u);

    ASSERT_NO_FATAL_FAILURE(harness.StopDriver());
  }

  // 2. Overlapping completions emitted during Stop()'s CancelAll must not trigger reset or delay
  // during teardown.
  {
    TestTxFrame frame1, frame2;
    std::atomic<bool> sent_in_cancel_all{false};

    TxTestHarness harness(/*mtu=*/1500);
    ASSERT_NO_FATAL_FAILURE(harness.Start());

    ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &frame1,
                                             payload, sizeof(payload)));
    ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &frame2,
                                             payload, sizeof(payload)));
    RunUntilEvent(harness.driver_test, [&] { return harness.QueuedTx() == 2u; });

    harness.SetOnCancelAllTx([&](FakeCdcEndpoint& ep) {
      sent_in_cancel_all.store(ep.CompleteBatch({
                                   CompletionSpec::Status(ZX_ERR_IO_REFUSED),
                                   CompletionSpec::Status(ZX_ERR_IO_INVALID),
                               }),
                               std::memory_order_release);
    });

    ASSERT_NO_FATAL_FAILURE(harness.StopDriver());
    FlushDriverAndEnv(harness.driver_test);
    EXPECT_TRUE(sent_in_cancel_all.load(std::memory_order_acquire));
    EXPECT_EQ(harness.ResetTxCount(), 0u);
    EXPECT_EQ(harness.drv()->tx_endpoint_delay_for_testing(), 0u);
  }
}

TEST(UsbCdcEcmStartTest, WriteCompleteAbortsPendingTxOnFailedReset) {
  // Non-recoverable and terminal TX reset failures abort pending ops and latch tx_aborted_ against
  // both re-entrant and subsequent QueueTx() calls.
  struct FailureCase {
    zx_status_t reset_err;
    zx_status_t tx_err;
    uint64_t expected_delay;
  };
  for (const auto& [reset_err, tx_err, expected_delay] : {
           FailureCase{
               .reset_err = ZX_ERR_NOT_SUPPORTED,
               .tx_err = ZX_ERR_IO_REFUSED,
               .expected_delay = 0u,
           },
           FailureCase{
               .reset_err = ZX_ERR_IO_NOT_PRESENT,
               .tx_err = ZX_ERR_IO_REFUSED,
               .expected_delay = 0u,
           },
           FailureCase{
               .reset_err = ZX_ERR_IO,
               .tx_err = ZX_ERR_IO_INVALID,
               .expected_delay = 10u,
           },
       }) {
    SCOPED_TRACE(std::string(zx_status_get_string(tx_err)) + " / reset " +
                 zx_status_get_string(reset_err));
    const uint8_t payload[64] = {1, 2, 3, 4};
    TestTxFrame frame1, frame2, frame3, frame_reentrant, frame_after;
    struct ReentrantCtx {
      usb_cdc_ecm::UsbCdcEcm* drv;
      size_t netbuf_size;
      const uint8_t* payload;
      size_t payload_len;
      TestTxFrame* frame2;
      TestTxFrame* frame_reentrant;
    } reentrant_ctx = {
        .drv = nullptr,
        .netbuf_size = 0,
        .payload = payload,
        .payload_len = sizeof(payload),
        .frame2 = &frame2,
        .frame_reentrant = &frame_reentrant,
    };

    TxTestHarness harness(/*mtu=*/std::nullopt);
    ASSERT_NO_FATAL_FAILURE(harness.Start());
    reentrant_ctx.drv = harness.drv();
    reentrant_ctx.netbuf_size = harness.info.netbuf_size;
    harness.SetResetEndpointStatus(reset_err);

    auto reentrant_cb = [](void* cookie, zx_status_t status, ethernet_netbuf_t*) {
      auto* ctx = static_cast<ReentrantCtx*>(cookie);
      ctx->frame2->status = status;
      QueueTestTxFrame(ctx->drv, ctx->netbuf_size, ctx->frame_reentrant, ctx->payload,
                       ctx->payload_len);
    };

    ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &frame1,
                                             payload, sizeof(payload)));
    ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &frame2,
                                             payload, sizeof(payload), reentrant_cb,
                                             &reentrant_ctx));
    ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &frame3,
                                             payload, sizeof(payload)));
    ASSERT_TRUE(frame1.status.has_value());
    EXPECT_OK(frame1.status.value());
    EXPECT_FALSE(frame2.status.has_value());
    EXPECT_FALSE(frame3.status.has_value());

    RunUntilEvent(harness.driver_test, [&] { return harness.QueuedTx() == 1u; });
    ASSERT_TRUE(harness.CompleteNextTx(tx_err));
    RunUntilEvent(harness.driver_test, [&] {
      return frame2.status.has_value() && frame_reentrant.status.has_value() &&
             frame3.status.has_value();
    });

    EXPECT_EQ(harness.ResetTxCount(), 1u);
    EXPECT_EQ(harness.drv()->tx_endpoint_delay_for_testing(), expected_delay);
    EXPECT_EQ(harness.QueuedTx(), 0u);
    ASSERT_TRUE(frame2.status.has_value());
    ASSERT_TRUE(frame_reentrant.status.has_value());
    ASSERT_TRUE(frame3.status.has_value());
    EXPECT_STATUS(frame2.status.value(), ZX_ERR_UNAVAILABLE);
    EXPECT_STATUS(frame_reentrant.status.value(), ZX_ERR_UNAVAILABLE);
    EXPECT_STATUS(frame3.status.value(), ZX_ERR_UNAVAILABLE);

    ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &frame_after,
                                             payload, sizeof(payload)));
    ASSERT_TRUE(frame_after.status.has_value());
    EXPECT_STATUS(frame_after.status.value(), ZX_ERR_UNAVAILABLE);
    EXPECT_EQ(harness.QueuedTx(), 0u);

    ASSERT_NO_FATAL_FAILURE(harness.StopDriver());
  }

  // Trailing IO_REFUSED and IO_INVALID completions after tx_aborted_ is latched must not call
  // ResetEndpoint() or increment tx_endpoint_delay_.
  {
    SCOPED_TRACE("trailing completions after failed reset");
    const uint8_t payload[64] = {1, 2, 3, 4};
    TestTxFrame frame1, frame_trailing_refused, frame_trailing_invalid, frame_during_reset,
        frame_after;
    bool queued_during_failed_reset = false;

    TxTestHarness harness(/*mtu=*/1500);
    ASSERT_NO_FATAL_FAILURE(harness.Start());

    ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &frame1,
                                             payload, sizeof(payload)));
    ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(harness.drv(), harness.info.netbuf_size,
                                             &frame_trailing_refused, payload, sizeof(payload)));
    ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(harness.drv(), harness.info.netbuf_size,
                                             &frame_trailing_invalid, payload, sizeof(payload)));
    RunUntilEvent(harness.driver_test, [&] { return harness.QueuedTx() == 3u; });

    harness.SetResetEndpointStatus(ZX_ERR_NOT_SUPPORTED);
    harness.SetOnResetEndpoint([&](uint8_t ep_addr) {
      if (ep_addr != kTestTxEpAddr) {
        return;
      }
      QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &frame_during_reset, payload,
                       sizeof(payload));
      queued_during_failed_reset = !frame_during_reset.status.has_value();
    });

    ASSERT_TRUE(harness.CompleteNextTx(ZX_ERR_IO_REFUSED));
    RunUntilEvent(harness.driver_test, [&] { return frame_during_reset.status.has_value(); });
    harness.ClearResetHook();

    EXPECT_TRUE(queued_during_failed_reset);
    EXPECT_EQ(harness.ResetTxCount(), 1u);
    ASSERT_TRUE(frame_during_reset.status.has_value());
    EXPECT_STATUS(frame_during_reset.status.value(), ZX_ERR_UNAVAILABLE);

    ASSERT_TRUE(harness.CompleteTxBatch({
        CompletionSpec::Status(ZX_ERR_IO_REFUSED),
        CompletionSpec::Status(ZX_ERR_IO_INVALID),
    }));
    FlushDriverAndEnv(harness.driver_test);
    EXPECT_EQ(harness.ResetTxCount(), 1u);
    EXPECT_EQ(harness.drv()->tx_endpoint_delay_for_testing(), 0u);

    ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &frame_after,
                                             payload, sizeof(payload)));
    ASSERT_TRUE(frame_after.status.has_value());
    EXPECT_STATUS(frame_after.status.value(), ZX_ERR_UNAVAILABLE);

    ASSERT_NO_FATAL_FAILURE(harness.StopDriver());
  }
}

TEST(UsbCdcEcmStartTest, WriteCompleteAbortsPendingTxOnTerminalAndNonRetryableErrors) {
  for (zx_status_t err : {
           ZX_ERR_IO_NOT_PRESENT,
           ZX_ERR_CANCELED,
           ZX_ERR_PEER_CLOSED,
           ZX_ERR_BAD_STATE,
           ZX_ERR_INVALID_ARGS,
           ZX_ERR_NOT_SUPPORTED,
           ZX_ERR_INTERNAL,
       }) {
    SCOPED_TRACE(zx_status_get_string(err));
    const uint8_t payload[64] = {1, 2, 3, 4};
    TestTxFrame frame1, frame2, frame_after;

    TxTestHarness harness(/*mtu=*/std::nullopt);
    ASSERT_NO_FATAL_FAILURE(harness.Start());

    ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &frame1,
                                             payload, sizeof(payload)));
    ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &frame2,
                                             payload, sizeof(payload)));
    ASSERT_TRUE(frame1.status.has_value());
    EXPECT_OK(frame1.status.value());
    EXPECT_FALSE(frame2.status.has_value());

    RunUntilEvent(harness.driver_test, [&] { return harness.QueuedTx() == 1u; });
    ASSERT_TRUE(harness.CompleteNextTx(err));
    RunUntilEvent(harness.driver_test, [&] { return frame2.status.has_value(); });

    EXPECT_EQ(harness.QueuedTx(), 0u);
    EXPECT_EQ(harness.ResetTxCount(), 0u);
    EXPECT_EQ(harness.drv()->tx_endpoint_delay_for_testing(), 0u);
    ASSERT_TRUE(frame2.status.has_value());
    EXPECT_STATUS(frame2.status.value(), ZX_ERR_UNAVAILABLE);

    ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &frame_after,
                                             payload, sizeof(payload)));
    ASSERT_TRUE(frame_after.status.has_value());
    EXPECT_STATUS(frame_after.status.value(), ZX_ERR_UNAVAILABLE);
    EXPECT_EQ(harness.QueuedTx(), 0u);

    ASSERT_NO_FATAL_FAILURE(harness.StopDriver());
  }
}

TEST_F(UsbCdcEcmDriverTest, SetPacketFilterModeSerializesConcurrentCalls) {
  usb_cdc_ecm::UsbCdcEcm* drv = driver_test().driver();
  constexpr uint16_t kInitialFilter = static_cast<uint16_t>(
      uint32_t{fdescriptor::kCdcPacketTypeDirected} | fdescriptor::kCdcPacketTypeBroadcast |
      fdescriptor::kCdcPacketTypeMulticast);
  constexpr uint16_t kPromiscFilter =
      static_cast<uint16_t>(uint32_t{kInitialFilter} | fdescriptor::kCdcPacketTypePromiscuous);
  ASSERT_EQ(drv->rx_packet_filter_for_testing(), kInitialFilter);
  ASSERT_EQ(LastPacketFilter(), kInitialFilter);

  struct ProbeResult {
    bool saw_overlap = false;
    zx_status_t status1 = ZX_ERR_INTERNAL;
    zx_status_t status2 = ZX_ERR_INTERNAL;
    size_t call_count = 0;
    size_t max_in_flight = 0;
    std::vector<uint16_t> observed_filters;
  };
  auto run_pair_probe = [&](std::initializer_list<zx_status_t> control_out_statuses,
                            int32_t promisc1, int32_t promisc2,
                            const std::function<void()>& while_first_blocked) {
    struct ProbeState {
      sync_completion_t entered_first;
      std::latch t2_started{1};
      std::atomic<bool> saw_overlap{false};
      fbl::Mutex lock;
      fit::callback<void()> first_finish __TA_GUARDED(lock);
      size_t call_count __TA_GUARDED(lock) = 0;
      size_t in_flight __TA_GUARDED(lock) = 0;
      size_t max_in_flight __TA_GUARDED(lock) = 0;
      std::vector<uint16_t> observed_filters __TA_GUARDED(lock);
      std::atomic<zx_status_t> status1{ZX_ERR_INTERNAL};
      std::atomic<zx_status_t> status2{ZX_ERR_INTERNAL};
    } state;

    auto release_first = [&] {
      fit::callback<void()> finish;
      {
        fbl::AutoLock guard(&state.lock);
        if (state.first_finish) {
          finish = std::move(state.first_finish);
          state.in_flight--;
        }
      }
      if (finish) {
        finish();
      }
    };

    std::thread t1;
    std::thread t2;
    auto cleanup = fit::defer([&] {
      release_first();
      if (t1.joinable()) {
        t1.join();
      }
      if (t2.joinable()) {
        t2.join();
      }
      SetOnControlOut(nullptr);
      SetControlOutStatus(ZX_OK);
    });

    SetControlOutStatuses(control_out_statuses);
    SetOnControlOut([&](uint8_t request, uint16_t value, fit::callback<void()> finish) {
      if (request != fidl::ToUnderlying(fdescriptor::CdcRequest::kSetEthernetPacketFilter)) {
        finish();
        return;
      }
      fit::callback<void()> overlapped_first;
      {
        fbl::AutoLock guard(&state.lock);
        const size_t call_num = ++state.call_count;
        state.in_flight++;
        state.max_in_flight = std::max(state.max_in_flight, state.in_flight);
        state.observed_filters.push_back(value);
        if (call_num == 1) {
          // Hold the async FIDL completer without blocking the environment dispatcher so a
          // regression that allows a second concurrent ControlTransfer would be observed
          // immediately.
          state.first_finish = std::move(finish);
          sync_completion_signal(&state.entered_first);
          return;
        }
        if (state.in_flight > 1) {
          state.saw_overlap.store(true, std::memory_order_release);
          if (state.first_finish) {
            overlapped_first = std::move(state.first_finish);
            state.in_flight--;
          }
        }
      }
      if (overlapped_first) {
        overlapped_first();
      }
      finish();
      {
        fbl::AutoLock guard(&state.lock);
        state.in_flight--;
      }
    });

    t1 = std::thread([&] {
      state.status1.store(
          drv->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, promisc1, nullptr, 0),
          std::memory_order_release);
    });
    EXPECT_OK(sync_completion_wait(&state.entered_first, ZX_TIME_INFINITE));

    if (while_first_blocked) {
      while_first_blocked();
    }

    t2 = std::thread([&] {
      state.t2_started.count_down();
      state.status2.store(
          drv->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, promisc2, nullptr, 0),
          std::memory_order_release);
    });
    state.t2_started.wait();
    cleanup.call();

    fbl::AutoLock guard(&state.lock);
    return ProbeResult{
        .saw_overlap = state.saw_overlap.load(std::memory_order_acquire),
        .status1 = state.status1.load(std::memory_order_acquire),
        .status2 = state.status2.load(std::memory_order_acquire),
        .call_count = state.call_count,
        .max_in_flight = state.max_in_flight,
        .observed_filters = std::move(state.observed_filters),
    };
  };

  auto verify_pair = [&](const char* label, const ProbeResult& probe, zx_status_t expected_status1,
                         zx_status_t expected_status2,
                         const std::vector<uint16_t>& expected_filters, uint16_t expected_final) {
    SCOPED_TRACE(label);
    EXPECT_FALSE(probe.saw_overlap);
    EXPECT_STATUS(probe.status1, expected_status1);
    EXPECT_STATUS(probe.status2, expected_status2);
    EXPECT_EQ(probe.call_count, 2u);
    EXPECT_EQ(probe.max_in_flight, 1u);
    EXPECT_EQ(probe.observed_filters, expected_filters);
    EXPECT_EQ(drv->rx_packet_filter_for_testing(), expected_final);
    EXPECT_EQ(LastPacketFilter(), expected_final);
  };

  // Holding packet_filter_mutex_ across blocking ControlOut() must not stall
  // paths that acquire ethernet_mutex_ or mutex_.
  {
    const ProbeResult probe = run_pair_probe({ZX_OK, ZX_OK}, 1, 0, [&] {
      ethernet_ifc_protocol_ops_t ifc_ops = {
          .status = [](void*, uint32_t) {},
          .recv = [](void*, const uint8_t*, size_t, uint32_t) {},
      };
      ethernet_ifc_protocol_t ifc = {.ops = &ifc_ops, .ctx = nullptr};
      const zx_status_t start_status = drv->EthernetImplStart(&ifc);
      EXPECT_OK(start_status);
      if (start_status == ZX_OK) {
        drv->EthernetImplStop();
      }
    });
    verify_pair("ok_ok_with_eth_lifecycle", probe, ZX_OK, ZX_OK, {kPromiscFilter, kInitialFilter},
                kInitialFilter);
  }

  // Stress concurrent multi-thread SetParam() updates and verify final driver/device filter
  // consistency (concurrent overlap detection is verified via async completers in run_pair_probe).
  constexpr size_t kStressThreads = 4;
  constexpr size_t kItersPerThread = 10;
  {
    std::atomic<size_t> call_count{0};
    auto clear_hook = fit::defer([&] { SetOnControlOut(nullptr); });
    SetOnControlOut([&](uint8_t request, uint16_t, fit::callback<void()> finish) {
      if (request == fidl::ToUnderlying(fdescriptor::CdcRequest::kSetEthernetPacketFilter)) {
        call_count.fetch_add(1, std::memory_order_relaxed);
      }
      finish();
    });

    std::latch stress_ready(kStressThreads);
    std::array<zx_status_t, kStressThreads> stress_statuses{};
    stress_statuses.fill(ZX_ERR_INTERNAL);
    std::vector<std::thread> stress_threads;
    stress_threads.reserve(kStressThreads);
    auto join_stress = fit::defer([&] {
      for (auto& thread : stress_threads) {
        if (thread.joinable()) {
          thread.join();
        }
      }
    });
    for (size_t idx = 0; idx < kStressThreads; ++idx) {
      stress_threads.emplace_back([&, idx] {
        stress_ready.arrive_and_wait();
        zx_status_t final_status = ZX_OK;
        for (size_t iter = 0; iter < kItersPerThread; ++iter) {
          const int32_t promisc = static_cast<int32_t>((idx + iter) % 2);
          const zx_status_t status =
              drv->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, promisc, nullptr, 0);
          if (status != ZX_OK) {
            final_status = status;
            break;
          }
        }
        stress_statuses[idx] = final_status;
      });
    }
    join_stress.call();
    clear_hook.call();
    for (zx_status_t status : stress_statuses) {
      EXPECT_OK(status);
    }
    EXPECT_EQ(call_count.load(std::memory_order_acquire), kStressThreads * kItersPerThread);
    EXPECT_EQ(drv->rx_packet_filter_for_testing(), LastPacketFilter());
  }

  // Verify successful updates persist, failing initial callers still allow
  // queued callers to advance, and failing queued callers leave
  // rx_packet_filter_ unmodified.
  EXPECT_OK(drv->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 1, nullptr, 0));
  EXPECT_EQ(drv->rx_packet_filter_for_testing(), kPromiscFilter);
  EXPECT_EQ(LastPacketFilter(), kPromiscFilter);

  {
    const ProbeResult fail_then_ok = run_pair_probe({ZX_ERR_IO, ZX_OK}, 0, 0, nullptr);
    verify_pair("fail_then_ok", fail_then_ok, ZX_ERR_IO, ZX_OK, {kInitialFilter, kInitialFilter},
                kInitialFilter);
  }

  EXPECT_OK(drv->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 1, nullptr, 0));
  EXPECT_EQ(drv->rx_packet_filter_for_testing(), kPromiscFilter);
  EXPECT_EQ(LastPacketFilter(), kPromiscFilter);

  {
    const ProbeResult ok_then_fail = run_pair_probe({ZX_OK, ZX_ERR_IO}, 0, 1, nullptr);
    verify_pair("ok_then_fail", ok_then_fail, ZX_OK, ZX_ERR_IO, {kInitialFilter, kPromiscFilter},
                kInitialFilter);
  }

  SetControlOutStatus(ZX_ERR_IO);
  EXPECT_STATUS(drv->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 1, nullptr, 0), ZX_ERR_IO);
  EXPECT_EQ(drv->rx_packet_filter_for_testing(), kInitialFilter);
  EXPECT_EQ(LastPacketFilter(), kInitialFilter);
  SetControlOutStatus(ZX_OK);
}

TEST(UsbCdcEcmStartTest, StartRollsBackEndpointsOnConnectOrRegisterFailure) {
  // 1. ConnectToEndpoint failure on 1st (INT), 2nd (TX), and 3rd (RX) endpoint must fail Start()
  // cleanly and close any earlier connected endpoint channels.
  struct ConnectFailCase {
    uint8_t fail_ep;
    std::vector<uint8_t> previously_connected;
  };
  for (const ConnectFailCase& test_case : {
           ConnectFailCase{
               .fail_ep = kTestIntEpAddr,
               .previously_connected = {},
           },
           ConnectFailCase{
               .fail_ep = kTestTxEpAddr,
               .previously_connected = {kTestIntEpAddr},
           },
           ConnectFailCase{
               .fail_ep = kTestRxEpAddr,
               .previously_connected = {kTestIntEpAddr, kTestTxEpAddr},
           },
       }) {
    SCOPED_TRACE(::testing::Message() << "ConnectToEndpoint fail ep=0x" << std::hex
                                      << static_cast<int>(test_case.fail_ep));
    DriverTest driver_test;
    driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      env.usb_fidl_server().SetConnectError(test_case.fail_ep, ZX_ERR_NOT_FOUND);
    });

    zx::result<> start_result = driver_test.StartDriver();
    EXPECT_STATUS(start_result.status_value(), ZX_ERR_INTERNAL);

    // Earlier endpoints must have their client channels closed by Start()'s rollback defer.
    for (uint8_t ep : test_case.previously_connected) {
      RunUntilEvent(driver_test, [&] { return GetUnbindCount(driver_test, ep) == 1u; });
      EXPECT_EQ(GetQueuedCount(driver_test, ep), 0u);
    }
    driver_test.RunInNodeContext(
        [](fdf_testing::TestNode& node) { EXPECT_TRUE(node.children().empty()); });
  }

  // 2. RegisterVmos failure (0 VMOs or partial allocation) on INT, TX, and RX endpoints must fail
  // Start() with ZX_ERR_NO_MEMORY and cleanly close all connected endpoints.
  struct RegisterFailCase {
    uint16_t mtu;
    uint8_t fail_ep;
    size_t vmo_limit;
    std::vector<uint8_t> connected_eps;
  };
  for (const RegisterFailCase& test_case : {
           RegisterFailCase{
               .mtu = kTestMtu,
               .fail_ep = kTestIntEpAddr,
               .vmo_limit = 0u,
               .connected_eps = {kTestIntEpAddr},
           },
           RegisterFailCase{
               .mtu = kTestMtu,
               .fail_ep = kTestTxEpAddr,
               .vmo_limit = 0u,
               .connected_eps = {kTestIntEpAddr, kTestTxEpAddr},
           },
           RegisterFailCase{
               .mtu = 1500,
               .fail_ep = kTestTxEpAddr,
               .vmo_limit = 5u,  // partial allocation (< 21)
               .connected_eps = {kTestIntEpAddr, kTestTxEpAddr},
           },
           RegisterFailCase{
               .mtu = kTestMtu,
               .fail_ep = kTestRxEpAddr,
               .vmo_limit = 0u,
               .connected_eps = {kTestIntEpAddr, kTestTxEpAddr, kTestRxEpAddr},
           },
           RegisterFailCase{
               .mtu = kTestMtu,
               .fail_ep = kTestRxEpAddr,
               .vmo_limit = 10u,  // partial allocation (< 64)
               .connected_eps = {kTestIntEpAddr, kTestTxEpAddr, kTestRxEpAddr},
           },
       }) {
    SCOPED_TRACE(::testing::Message()
                 << "RegisterVmos fail ep=0x" << std::hex << static_cast<int>(test_case.fail_ep)
                 << std::dec << " limit=" << test_case.vmo_limit);
    DriverTest driver_test;
    driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      env.usb_fidl_server().set_descriptors(BuildValidCdcEcmDescriptors(test_case.mtu));
      env.usb_fidl_server().Endpoint(test_case.fail_ep).SetRegisterVmoLimit(test_case.vmo_limit);
    });

    zx::result<> start_result = driver_test.StartDriver();
    EXPECT_STATUS(start_result.status_value(), ZX_ERR_NO_MEMORY);

    for (uint8_t ep : test_case.connected_eps) {
      RunUntilEvent(driver_test, [&] { return GetUnbindCount(driver_test, ep) == 1u; });
      EXPECT_EQ(GetQueuedCount(driver_test, ep), 0u);
    }
    driver_test.RunInNodeContext(
        [](fdf_testing::TestNode& node) { EXPECT_TRUE(node.children().empty()); });
  }
}

TEST(UsbCdcEcmStartTest, UnexpectedEndpointUnbindMarksOfflineAndAbortsPendingTx) {
  for (uint8_t disconnect_ep : {kTestIntEpAddr, kTestRxEpAddr, kTestTxEpAddr}) {
    SCOPED_TRACE(::testing::Message()
                 << "disconnect_ep=0x" << std::hex << static_cast<int>(disconnect_ep));
    DriverTest driver_test;
    ASSERT_OK(driver_test.StartDriver().status_value());
    RunUntilEvent(driver_test, [&] { return GetQueuedCount(driver_test, kTestIntEpAddr) == 1u; });

    usb_cdc_ecm::UsbCdcEcm* drv = driver_test.driver();
    ethernet_info_t info = {};
    ASSERT_OK(drv->EthernetImplQuery(0, &info));

    std::vector<uint32_t> status_history;
    ethernet_ifc_protocol_t ifc = StatusHistoryEthernetIfc(&status_history);
    auto stop_eth = fit::defer([drv] { drv->EthernetImplStop(); });
    ASSERT_OK(drv->EthernetImplStart(&ifc));
    ASSERT_EQ(status_history, (std::vector<uint32_t>{0u}));

    // Transition online so RX is armed and online_ == true.
    ASSERT_NO_FATAL_FAILURE(SendNetworkConnectionNotification(driver_test, true));
    RunUntilEvent(driver_test, [&] {
      return GetQueuedCount(driver_test, kTestRxEpAddr) == usb_cdc_ecm::UsbCdcEcm::kMaxRxRequests;
    });
    ASSERT_EQ(status_history, (std::vector<uint32_t>{0u, ETHERNET_STATUS_ONLINE}));

    // Queue 1 in-flight TX frame (fills the 1-request pool at kTestMtu) plus 2 pending TX frames.
    const uint8_t payload[64] = {0xde, 0xad, 0xbe, 0xef};
    TestTxFrame frame1, frame2, frame3, frame_after;
    QueueTestTxFrame(drv, info.netbuf_size, &frame1, payload, sizeof(payload));
    QueueTestTxFrame(drv, info.netbuf_size, &frame2, payload, sizeof(payload));
    QueueTestTxFrame(drv, info.netbuf_size, &frame3, payload, sizeof(payload));
    ASSERT_TRUE(frame1.status.has_value());
    EXPECT_OK(frame1.status.value());
    EXPECT_FALSE(frame2.status.has_value());
    EXPECT_FALSE(frame3.status.has_value());
    RunUntilEvent(driver_test, [&] { return GetQueuedCount(driver_test, kTestTxEpAddr) == 1u; });

    // Disconnect the selected endpoint server channel unexpectedly while online.
    driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      env.usb_fidl_server().Endpoint(disconnect_ep).Disconnect(ZX_ERR_PEER_CLOSED);
    });

    // OnEndpointUnbind must mark the link offline and complete all pending TX frames with
    // ZX_ERR_UNAVAILABLE.
    RunUntilEvent(driver_test, [&] {
      return status_history.size() == 3u && frame2.status.has_value() && frame3.status.has_value();
    });
    EXPECT_EQ(status_history, (std::vector<uint32_t>{0u, ETHERNET_STATUS_ONLINE, 0u}));
    ASSERT_TRUE(frame2.status.has_value());
    ASSERT_TRUE(frame3.status.has_value());
    EXPECT_STATUS(frame2.status.value(), ZX_ERR_UNAVAILABLE);
    EXPECT_STATUS(frame3.status.value(), ZX_ERR_UNAVAILABLE);

    // Subsequent TX requests must be rejected immediately with ZX_ERR_UNAVAILABLE.
    QueueTestTxFrame(drv, info.netbuf_size, &frame_after, payload, sizeof(payload));
    ASSERT_TRUE(frame_after.status.has_value());
    EXPECT_STATUS(frame_after.status.value(), ZX_ERR_UNAVAILABLE);

    // Also verify Stop() tolerates CancelAll returning ZX_ERR_IO_NOT_PRESENT on a remaining
    // connected endpoint in addition to ZX_ERR_PEER_CLOSED on the disconnected endpoint.
    const uint8_t other_ep = disconnect_ep == kTestRxEpAddr ? kTestTxEpAddr : kTestRxEpAddr;
    driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      env.usb_fidl_server().Endpoint(other_ep).SetCancelAllStatus(ZX_ERR_IO_NOT_PRESENT);
    });

    stop_eth.call();
    ASSERT_OK(driver_test.StopDriver().status_value());
  }
}

TEST_F(UsbCdcEcmDriverTest, MalformedCompletionsAreSafelyIgnored) {
  usb_cdc_ecm::UsbCdcEcm* drv = driver_test().driver();
  ethernet_info_t info = {};
  ASSERT_OK(drv->EthernetImplQuery(0, &info));

  RecordedEthernetIfcState ifc_state;
  ethernet_ifc_protocol_t ifc = RecordingEthernetIfc(&ifc_state);
  auto stop_eth = fit::defer([drv] { drv->EthernetImplStop(); });
  ASSERT_OK(drv->EthernetImplStart(&ifc));

  auto make_bad_vmo_completion = [](uint64_t bad_vmo_id) {
    std::vector<frequest::BufferRegion> regions;
    regions.push_back(frequest::BufferRegion().vmo_id(bad_vmo_id).offset(0).size(64));
    frequest::Request req;
    req.data(std::move(regions));
    return std::move(
        fendpoint::Completion().request(std::move(req)).status(ZX_OK).transfer_size(64));
  };
  auto make_missing_request_completion = [] {
    return std::move(fendpoint::Completion().status(ZX_OK).transfer_size(16));
  };
  auto make_empty_data_completion = [] {
    frequest::Request req;
    req.data(std::vector<frequest::BufferRegion>{});
    return std::move(
        fendpoint::Completion().request(std::move(req)).status(ZX_OK).transfer_size(0));
  };

  // Exercise RX malformed completions when rx_requests_in_flight_ == 0 to verify underflow guards.
  {
    std::vector<fendpoint::Completion> bad_rx;
    bad_rx.push_back(make_missing_request_completion());
    bad_rx.push_back(make_bad_vmo_completion(0xdeadbeefULL));
    ASSERT_TRUE(SendRawCompletions(kTestRxEpAddr, std::move(bad_rx)));
    FlushDriverAndEnv(driver_test());
    EXPECT_TRUE(ifc_state.received_frames.empty());
  }

  // Go online and verify malformed completions on INT, RX, and TX endpoints (missing .request(),
  // unknown vmo_id, empty data regions, and transfer_size > max buffer size) are safely ignored.
  ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(true));
  constexpr size_t kRxPoolSize = usb_cdc_ecm::UsbCdcEcm::kMaxRxRequests;
  RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestRxEpAddr) == kRxPoolSize; });

  // 1. Malformed INT completions: missing request, unknown vmo_id, empty data, and oversized
  // transfer_size (> kTestIntMaxPacketSize).
  {
    std::vector<fendpoint::Completion> bad_int;
    bad_int.push_back(make_missing_request_completion());
    bad_int.push_back(make_bad_vmo_completion(0xbad1ULL));
    bad_int.push_back(make_empty_data_completion());
    ASSERT_TRUE(SendRawCompletions(kTestIntEpAddr, std::move(bad_int)));
    FlushDriverAndEnv(driver_test());
    EXPECT_EQ(QueuedCount(kTestIntEpAddr), 1u);

    // Oversized transfer_size on a real INT request must fail MapAndInvalidateInBuffer without
    // crashing and still re-queue the valid request.
    const size_t prev_total = TotalQueuedCount(kTestIntEpAddr);
    ASSERT_TRUE(CompleteNext(kTestIntEpAddr, ZX_OK, kTestIntMaxPacketSize + 1));
    RunUntilEvent(driver_test(),
                  [&] { return TotalQueuedCount(kTestIntEpAddr) == prev_total + 1; });
    EXPECT_EQ(drv->us_bps(), 0u);
    EXPECT_EQ(drv->ds_bps(), 0u);
    EXPECT_EQ(QueuedCount(kTestIntEpAddr), 1u);
  }

  // 2. Malformed RX completions: missing request, unknown vmo_id, empty data, and oversized
  // transfer_size (> mtu_).
  {
    std::vector<fendpoint::Completion> bad_rx;
    bad_rx.push_back(make_missing_request_completion());
    bad_rx.push_back(make_bad_vmo_completion(0xbad2ULL));
    bad_rx.push_back(make_empty_data_completion());
    ASSERT_TRUE(SendRawCompletions(kTestRxEpAddr, std::move(bad_rx)));
    FlushDriverAndEnv(driver_test());
    EXPECT_TRUE(ifc_state.received_frames.empty());

    // Oversized transfer_size (> kTestMtu) on a real RX request must not invoke ethernet_ifc_recv
    // and must still re-queue the valid request.
    const size_t prev_total = TotalQueuedCount(kTestRxEpAddr);
    ASSERT_TRUE(CompleteNext(kTestRxEpAddr, ZX_OK, static_cast<size_t>(kTestMtu) + 1));
    RunUntilEvent(driver_test(), [&] { return TotalQueuedCount(kTestRxEpAddr) == prev_total + 1; });
    EXPECT_TRUE(ifc_state.received_frames.empty());
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), kRxPoolSize);
  }

  // 3. Malformed TX completions: missing request, unknown vmo_id, empty data, and oversized
  // transfer_size (> mtu_) on a real TX request.
  {
    std::vector<fendpoint::Completion> bad_tx;
    bad_tx.push_back(make_missing_request_completion());
    bad_tx.push_back(make_bad_vmo_completion(0xbad3ULL));
    bad_tx.push_back(make_empty_data_completion());
    ASSERT_TRUE(SendRawCompletions(kTestTxEpAddr, std::move(bad_tx)));
    FlushDriverAndEnv(driver_test());

    const std::vector<uint8_t> tx_payload = {0x01, 0x02, 0x03, 0x04};
    TestTxFrame frame1, frame2;
    QueueTestTxFrame(drv, info.netbuf_size, &frame1, tx_payload.data(), tx_payload.size());
    ASSERT_TRUE(frame1.status.has_value());
    EXPECT_OK(frame1.status.value());
    RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestTxEpAddr) == 1u; });

    // Completing TX with transfer_size > mtu_ returns the request to the pool cleanly.
    ASSERT_TRUE(CompleteNext(kTestTxEpAddr, ZX_OK, static_cast<size_t>(kTestMtu) + 1));
    FlushDriverAndEnv(driver_test());

    // Verify TX remains healthy afterwards.
    QueueTestTxFrame(drv, info.netbuf_size, &frame2, tx_payload.data(), tx_payload.size());
    ASSERT_TRUE(frame2.status.has_value());
    EXPECT_OK(frame2.status.value());
    RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestTxEpAddr) == 1u; });
    ASSERT_TRUE(CompleteNext(kTestTxEpAddr, ZX_OK, tx_payload.size()));
    FlushDriverAndEnv(driver_test());
  }

  // Verify RX and INT remain fully operational after all malformed completions.
  {
    const std::vector<uint8_t> valid_frame = {0xca, 0xfe, 0xba, 0xbe};
    const size_t prev_total = TotalQueuedCount(kTestRxEpAddr);
    ASSERT_TRUE(CompleteNext(kTestRxEpAddr, ZX_OK, valid_frame));
    RunUntilEvent(driver_test(), [&] { return TotalQueuedCount(kTestRxEpAddr) == prev_total + 1; });
    ASSERT_EQ(ifc_state.received_frames.size(), 1u);
    EXPECT_EQ(ifc_state.received_frames[0], valid_frame);
  }
  ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(false));
  EXPECT_EQ(ifc_state.status_history.back(), 0u);
}

TEST_F(UsbCdcEcmDriverTest, BatchedRxCompletionsDeliverAllFramesInOrder) {
  constexpr size_t kRxPoolSize = usb_cdc_ecm::UsbCdcEcm::kMaxRxRequests;
  usb_cdc_ecm::UsbCdcEcm* drv = driver_test().driver();

  RecordedEthernetIfcState ifc_state;
  ethernet_ifc_protocol_t ifc = RecordingEthernetIfc(&ifc_state);
  auto stop_eth = fit::defer([drv] { drv->EthernetImplStop(); });
  ASSERT_OK(drv->EthernetImplStart(&ifc));
  ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(true));
  RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestRxEpAddr) == kRxPoolSize; });

  // 1. Single OnCompletion carrying 4 ZX_OK RX frames delivers all 4 in exact order and requeues
  // all 4 buffers.
  const std::vector<uint8_t> frame_a = {0x01, 0x02};
  const std::vector<uint8_t> frame_b = {0x10, 0x20, 0x30};
  const std::vector<uint8_t> frame_c = {0xaa, 0xbb, 0xcc, 0xdd};
  const std::vector<uint8_t> frame_d = {0xfe};
  {
    const size_t prev_total = TotalQueuedCount(kTestRxEpAddr);
    ASSERT_TRUE(CompleteBatch(kTestRxEpAddr, {
                                                 CompletionSpec::Data(ZX_OK, frame_a),
                                                 CompletionSpec::Data(ZX_OK, frame_b),
                                                 CompletionSpec::Data(ZX_OK, frame_c),
                                                 CompletionSpec::Data(ZX_OK, frame_d),
                                             }));
    RunUntilEvent(driver_test(), [&] { return TotalQueuedCount(kTestRxEpAddr) == prev_total + 4; });
    ASSERT_EQ(ifc_state.received_frames.size(), 4u);
    EXPECT_EQ(ifc_state.received_frames[0], frame_a);
    EXPECT_EQ(ifc_state.received_frames[1], frame_b);
    EXPECT_EQ(ifc_state.received_frames[2], frame_c);
    EXPECT_EQ(ifc_state.received_frames[3], frame_d);
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), kRxPoolSize);
  }

  // 2. Mixed batch [ZX_OK, ZX_ERR_IO_NOT_PRESENT] delivers the valid frame preceding the
  // disconnect and parks both buffers without requeuing.
  const std::vector<uint8_t> frame_e = {0x42, 0x43, 0x44};
  {
    const size_t prev_total = TotalQueuedCount(kTestRxEpAddr);
    ASSERT_TRUE(CompleteBatch(kTestRxEpAddr, {
                                                 CompletionSpec::Data(ZX_OK, frame_e),
                                                 CompletionSpec::Status(ZX_ERR_IO_NOT_PRESENT),
                                             }));
    RunUntilEvent(driver_test(), [&] { return ifc_state.received_frames.size() == 5u; });
    FlushDriverAndEnv(driver_test());
    EXPECT_EQ(ifc_state.received_frames[4], frame_e);
    EXPECT_EQ(TotalQueuedCount(kTestRxEpAddr), prev_total);
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), kRxPoolSize - 2);
  }

  // 3. Mixed batch [ZX_OK, ZX_ERR_IO_NOT_PRESENT, ZX_OK] delivers only the frame before the
  // disconnect, suppresses delivery after disconnect, and parks all 3 buffers without requeuing.
  const std::vector<uint8_t> frame_f = {0x77, 0x88};
  const std::vector<uint8_t> frame_g = {0x99, 0xaa};
  {
    const size_t prev_total = TotalQueuedCount(kTestRxEpAddr);
    ASSERT_TRUE(CompleteBatch(kTestRxEpAddr, {
                                                 CompletionSpec::Data(ZX_OK, frame_f),
                                                 CompletionSpec::Status(ZX_ERR_IO_NOT_PRESENT),
                                                 CompletionSpec::Data(ZX_OK, frame_g),
                                             }));
    RunUntilEvent(driver_test(), [&] { return ifc_state.received_frames.size() == 6u; });
    FlushDriverAndEnv(driver_test());
    EXPECT_EQ(ifc_state.received_frames.size(), 6u);
    EXPECT_EQ(ifc_state.received_frames[5], frame_f);
    EXPECT_EQ(TotalQueuedCount(kTestRxEpAddr), prev_total);
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), kRxPoolSize - 5);
  }
}

TEST_F(UsbCdcEcmDriverTest, ReadCompleteBatchCoalescesResetAndSkipsOnTerminalOrNonRetryableError) {
  constexpr size_t kRxPoolSize = usb_cdc_ecm::UsbCdcEcm::kMaxRxRequests;
  usb_cdc_ecm::UsbCdcEcm* drv = driver_test().driver();
  std::vector<uint32_t> status_history;
  ethernet_ifc_protocol_t ifc = StatusHistoryEthernetIfc(&status_history);
  auto stop_eth = fit::defer([drv] { drv->EthernetImplStop(); });
  ASSERT_OK(drv->EthernetImplStart(&ifc));
  ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(true));
  RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestRxEpAddr) == kRxPoolSize; });

  // 1. Batched [IO_REFUSED, IO_INVALID] performs 1 coalesced reset, steps RX delay once, and
  // requeues both requests.
  {
    const size_t prev_total = TotalQueuedCount(kTestRxEpAddr);
    ASSERT_TRUE(CompleteBatch(kTestRxEpAddr, {
                                                 CompletionSpec::Status(ZX_ERR_IO_REFUSED),
                                                 CompletionSpec::Status(ZX_ERR_IO_INVALID),
                                             }));
    RunUntilEvent(driver_test(), [&] { return TotalQueuedCount(kTestRxEpAddr) == prev_total + 2; });
    EXPECT_EQ(ResetEndpointCount(kTestRxEpAddr), 1u);
    EXPECT_EQ(drv->rx_endpoint_delay_for_testing(), 10u);
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), kRxPoolSize);
  }

  // 2. Batched [IO_REFUSED, BAD_STATE] skips ResetEndpoint and parks both requests without
  // requeuing.
  {
    const size_t prev_total = TotalQueuedCount(kTestRxEpAddr);
    ASSERT_TRUE(CompleteBatch(kTestRxEpAddr, {
                                                 CompletionSpec::Status(ZX_ERR_IO_REFUSED),
                                                 CompletionSpec::Status(ZX_ERR_BAD_STATE),
                                             }));
    FlushDriverAndEnv(driver_test());
    EXPECT_EQ(ResetEndpointCount(kTestRxEpAddr), 1u);
    EXPECT_EQ(drv->rx_endpoint_delay_for_testing(), 10u);
    EXPECT_EQ(TotalQueuedCount(kTestRxEpAddr), prev_total);
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), kRxPoolSize - 2);
  }

  // 3. Batched [IO_INVALID, IO_NOT_PRESENT] skips ResetEndpoint and delay increment, and parks
  // both requests without requeuing.
  {
    const size_t prev_total = TotalQueuedCount(kTestRxEpAddr);
    ASSERT_TRUE(CompleteBatch(kTestRxEpAddr, {
                                                 CompletionSpec::Status(ZX_ERR_IO_INVALID),
                                                 CompletionSpec::Status(ZX_ERR_IO_NOT_PRESENT),
                                             }));
    FlushDriverAndEnv(driver_test());
    EXPECT_EQ(ResetEndpointCount(kTestRxEpAddr), 1u);
    EXPECT_EQ(drv->rx_endpoint_delay_for_testing(), 10u);
    EXPECT_EQ(TotalQueuedCount(kTestRxEpAddr), prev_total);
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), kRxPoolSize - 4);
  }

  // 4. Batched [IO_INVALID, INVALID_ARGS] (non-retryable) skips ResetEndpoint and delay increment,
  // and parks both requests without requeuing.
  {
    const size_t prev_total = TotalQueuedCount(kTestRxEpAddr);
    ASSERT_TRUE(CompleteBatch(kTestRxEpAddr, {
                                                 CompletionSpec::Status(ZX_ERR_IO_INVALID),
                                                 CompletionSpec::Status(ZX_ERR_INVALID_ARGS),
                                             }));
    FlushDriverAndEnv(driver_test());
    EXPECT_EQ(ResetEndpointCount(kTestRxEpAddr), 1u);
    EXPECT_EQ(drv->rx_endpoint_delay_for_testing(), 10u);
    EXPECT_EQ(TotalQueuedCount(kTestRxEpAddr), prev_total);
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), kRxPoolSize - 6);
  }
  EXPECT_EQ(status_history, (std::vector<uint32_t>{0u, ETHERNET_STATUS_ONLINE}));
}

TEST(UsbCdcEcmStartTest, ReadCompleteParksOnNonRetryableStatusesAndFailedReset) {
  constexpr size_t kRxPoolSize = usb_cdc_ecm::UsbCdcEcm::kMaxRxRequests;

  // 1. Non-retryable RX errors park requests without ResetEndpoint and mark link offline upon
  // exhaustion, then recover on a subsequent online notification.
  for (zx_status_t err : {ZX_ERR_INVALID_ARGS, ZX_ERR_NOT_SUPPORTED, ZX_ERR_INTERNAL}) {
    SCOPED_TRACE(std::string("non-retryable RX ") + zx_status_get_string(err));
    DriverTest driver_test;
    ASSERT_OK(driver_test.StartDriver().status_value());
    RunUntilEvent(driver_test, [&] { return GetQueuedCount(driver_test, kTestIntEpAddr) == 1u; });

    usb_cdc_ecm::UsbCdcEcm* drv = driver_test.driver();
    std::vector<uint32_t> status_history;
    ethernet_ifc_protocol_t ifc = StatusHistoryEthernetIfc(&status_history);
    auto stop_eth = fit::defer([drv] { drv->EthernetImplStop(); });
    ASSERT_OK(drv->EthernetImplStart(&ifc));

    ASSERT_NO_FATAL_FAILURE(SendNetworkConnectionNotification(driver_test, true));
    RunUntilEvent(driver_test,
                  [&] { return GetQueuedCount(driver_test, kTestRxEpAddr) == kRxPoolSize; });
    ASSERT_EQ(status_history, (std::vector<uint32_t>{0u, ETHERNET_STATUS_ONLINE}));

    const size_t prev_total = GetTotalQueuedCount(driver_test, kTestRxEpAddr);
    bool completed = false;
    driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      completed = env.usb_fidl_server().Endpoint(kTestRxEpAddr).CompleteNext(err);
    });
    ASSERT_TRUE(completed);
    FlushDriverAndEnv(driver_test);
    EXPECT_EQ(GetTotalQueuedCount(driver_test, kTestRxEpAddr), prev_total);
    EXPECT_EQ(GetQueuedCount(driver_test, kTestRxEpAddr), kRxPoolSize - 1);
    EXPECT_EQ(GetResetEndpointCount(driver_test, kTestRxEpAddr), 0u);
    EXPECT_EQ(status_history.size(), 2u);

    driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      completed = env.usb_fidl_server()
                      .Endpoint(kTestRxEpAddr)
                      .CompleteBatch(std::vector<CompletionSpec>(kRxPoolSize - 1,
                                                                 CompletionSpec::Status(err)));
    });
    ASSERT_TRUE(completed);
    RunUntilEvent(driver_test, [&] { return status_history.size() == 3u; });
    EXPECT_EQ(GetQueuedCount(driver_test, kTestRxEpAddr), 0u);
    EXPECT_EQ(GetResetEndpointCount(driver_test, kTestRxEpAddr), 0u);
    EXPECT_EQ(status_history, (std::vector<uint32_t>{0u, ETHERNET_STATUS_ONLINE, 0u}));

    // Subsequent online notification re-arms all RX requests.
    ASSERT_NO_FATAL_FAILURE(SendNetworkConnectionNotification(driver_test, true));
    RunUntilEvent(driver_test,
                  [&] { return GetQueuedCount(driver_test, kTestRxEpAddr) == kRxPoolSize; });
    EXPECT_EQ(status_history,
              (std::vector<uint32_t>{0u, ETHERNET_STATUS_ONLINE, 0u, ETHERNET_STATUS_ONLINE}));

    stop_eth.call();
    ASSERT_OK(driver_test.StopDriver().status_value());
  }

  // 2. ResetEndpoint returning ZX_ERR_INVALID_ARGS (xHCI non-stalled endpoint) is treated as OK
  // and continues requeuing RX requests on both IO_REFUSED and IO_INVALID.
  {
    SCOPED_TRACE("RX ResetEndpoint ZX_ERR_INVALID_ARGS recovers");
    DriverTest driver_test;
    ASSERT_OK(driver_test.StartDriver().status_value());
    RunUntilEvent(driver_test, [&] { return GetQueuedCount(driver_test, kTestIntEpAddr) == 1u; });

    usb_cdc_ecm::UsbCdcEcm* drv = driver_test.driver();
    std::vector<uint32_t> status_history;
    ethernet_ifc_protocol_t ifc = StatusHistoryEthernetIfc(&status_history);
    auto stop_eth = fit::defer([drv] { drv->EthernetImplStop(); });
    ASSERT_OK(drv->EthernetImplStart(&ifc));
    ASSERT_NO_FATAL_FAILURE(SendNetworkConnectionNotification(driver_test, true));
    RunUntilEvent(driver_test,
                  [&] { return GetQueuedCount(driver_test, kTestRxEpAddr) == kRxPoolSize; });

    driver_test.RunInEnvironmentTypeContext([](UsbCdcEcmTestEnvironment& env) {
      env.usb_fidl_server().set_reset_endpoint_status(ZX_ERR_INVALID_ARGS);
    });

    for (const auto& [err, expected_resets, expected_delay] : {
             std::tuple{ZX_ERR_IO_REFUSED, size_t{1}, uint64_t{0}},
             std::tuple{ZX_ERR_IO_INVALID, size_t{2}, uint64_t{10}},
         }) {
      const size_t prev_total = GetTotalQueuedCount(driver_test, kTestRxEpAddr);
      bool completed = false;
      driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
        completed = env.usb_fidl_server().Endpoint(kTestRxEpAddr).CompleteNext(err);
      });
      ASSERT_TRUE(completed);
      RunUntilEvent(driver_test, [&] {
        return GetTotalQueuedCount(driver_test, kTestRxEpAddr) == prev_total + 1;
      });
      EXPECT_EQ(GetResetEndpointCount(driver_test, kTestRxEpAddr), expected_resets);
      EXPECT_EQ(drv->rx_endpoint_delay_for_testing(), expected_delay);
      EXPECT_EQ(GetQueuedCount(driver_test, kTestRxEpAddr), kRxPoolSize);
    }
    EXPECT_EQ(status_history, (std::vector<uint32_t>{0u, ETHERNET_STATUS_ONLINE}));

    stop_eth.call();
    ASSERT_OK(driver_test.StopDriver().status_value());
  }

  // 3. Failed RX ResetEndpoint (ZX_ERR_IO, ZX_ERR_NOT_SUPPORTED) parks buffers without requeuing
  // and marks link offline when all RX buffers are exhausted; disconnect status
  // (ZX_ERR_IO_NOT_PRESENT) parks without flipping offline.
  struct ResetFailureCase {
    zx_status_t reset_err;
    bool expect_offline;
  };
  for (const ResetFailureCase& test_case : {
           ResetFailureCase{.reset_err = ZX_ERR_IO, .expect_offline = true},
           ResetFailureCase{.reset_err = ZX_ERR_NOT_SUPPORTED, .expect_offline = true},
           ResetFailureCase{.reset_err = ZX_ERR_IO_NOT_PRESENT, .expect_offline = false},
       }) {
    SCOPED_TRACE(std::string("RX ResetEndpoint fail ") + zx_status_get_string(test_case.reset_err));
    DriverTest driver_test;
    ASSERT_OK(driver_test.StartDriver().status_value());
    RunUntilEvent(driver_test, [&] { return GetQueuedCount(driver_test, kTestIntEpAddr) == 1u; });

    usb_cdc_ecm::UsbCdcEcm* drv = driver_test.driver();
    std::vector<uint32_t> status_history;
    ethernet_ifc_protocol_t ifc = StatusHistoryEthernetIfc(&status_history);
    auto stop_eth = fit::defer([drv] { drv->EthernetImplStop(); });
    ASSERT_OK(drv->EthernetImplStart(&ifc));
    ASSERT_NO_FATAL_FAILURE(SendNetworkConnectionNotification(driver_test, true));
    RunUntilEvent(driver_test,
                  [&] { return GetQueuedCount(driver_test, kTestRxEpAddr) == kRxPoolSize; });

    driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      env.usb_fidl_server().set_reset_endpoint_status(test_case.reset_err);
    });

    const size_t prev_total = GetTotalQueuedCount(driver_test, kTestRxEpAddr);
    bool completed = false;
    driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      completed = env.usb_fidl_server().Endpoint(kTestRxEpAddr).CompleteNext(ZX_ERR_IO_REFUSED);
    });
    ASSERT_TRUE(completed);
    FlushDriverAndEnv(driver_test);
    EXPECT_EQ(GetResetEndpointCount(driver_test, kTestRxEpAddr), 1u);
    EXPECT_EQ(GetTotalQueuedCount(driver_test, kTestRxEpAddr), prev_total);
    EXPECT_EQ(GetQueuedCount(driver_test, kTestRxEpAddr), kRxPoolSize - 1);
    EXPECT_EQ(status_history.size(), 2u);

    driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      completed = env.usb_fidl_server()
                      .Endpoint(kTestRxEpAddr)
                      .CompleteBatch(std::vector<CompletionSpec>(
                          kRxPoolSize - 1, CompletionSpec::Status(ZX_ERR_IO_REFUSED)));
    });
    ASSERT_TRUE(completed);
    if (test_case.expect_offline) {
      RunUntilEvent(driver_test, [&] { return status_history.size() == 3u; });
      EXPECT_EQ(status_history, (std::vector<uint32_t>{0u, ETHERNET_STATUS_ONLINE, 0u}));
    } else {
      FlushDriverAndEnv(driver_test);
      EXPECT_EQ(status_history, (std::vector<uint32_t>{0u, ETHERNET_STATUS_ONLINE}));
    }
    EXPECT_EQ(GetResetEndpointCount(driver_test, kTestRxEpAddr), 2u);
    EXPECT_EQ(GetQueuedCount(driver_test, kTestRxEpAddr), 0u);

    stop_eth.call();
    ASSERT_OK(driver_test.StopDriver().status_value());
  }
}

TEST(UsbCdcEcmStartTest, InterruptCompleteStopsOnTerminalNonRetryableAndFailedReset) {
  // 1. ZX_ERR_BAD_STATE and non-retryable statuses stop interrupt requeuing without calling
  // ResetEndpoint.
  for (zx_status_t err :
       {ZX_ERR_BAD_STATE, ZX_ERR_INVALID_ARGS, ZX_ERR_NOT_SUPPORTED, ZX_ERR_INTERNAL}) {
    SCOPED_TRACE(std::string("INT status ") + zx_status_get_string(err));
    DriverTest driver_test;
    ASSERT_OK(driver_test.StartDriver().status_value());
    RunUntilEvent(driver_test, [&] { return GetQueuedCount(driver_test, kTestIntEpAddr) == 1u; });

    const size_t prev_total = GetTotalQueuedCount(driver_test, kTestIntEpAddr);
    bool completed = false;
    driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      completed = env.usb_fidl_server().Endpoint(kTestIntEpAddr).CompleteNext(err);
    });
    ASSERT_TRUE(completed);
    FlushDriverAndEnv(driver_test);

    EXPECT_EQ(GetResetEndpointCount(driver_test, kTestIntEpAddr), 0u);
    EXPECT_EQ(GetTotalQueuedCount(driver_test, kTestIntEpAddr), prev_total);
    EXPECT_EQ(GetQueuedCount(driver_test, kTestIntEpAddr), 0u);

    ASSERT_OK(driver_test.StopDriver().status_value());
  }

  // 2. Interrupt ResetEndpoint returning ZX_ERR_INVALID_ARGS is treated as OK and keeps polling.
  {
    SCOPED_TRACE("INT ResetEndpoint ZX_ERR_INVALID_ARGS recovers");
    DriverTest driver_test;
    ASSERT_OK(driver_test.StartDriver().status_value());
    RunUntilEvent(driver_test, [&] { return GetQueuedCount(driver_test, kTestIntEpAddr) == 1u; });

    driver_test.RunInEnvironmentTypeContext([](UsbCdcEcmTestEnvironment& env) {
      env.usb_fidl_server().set_reset_endpoint_status(ZX_ERR_INVALID_ARGS);
    });

    for (const auto& [err, expected_resets] : {
             std::pair{ZX_ERR_IO_REFUSED, size_t{1}},
             std::pair{ZX_ERR_IO_INVALID, size_t{2}},
         }) {
      const size_t prev_total = GetTotalQueuedCount(driver_test, kTestIntEpAddr);
      bool completed = false;
      driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
        completed = env.usb_fidl_server().Endpoint(kTestIntEpAddr).CompleteNext(err);
      });
      ASSERT_TRUE(completed);
      RunUntilEvent(driver_test, [&] {
        return GetTotalQueuedCount(driver_test, kTestIntEpAddr) == prev_total + 1;
      });
      EXPECT_EQ(GetResetEndpointCount(driver_test, kTestIntEpAddr), expected_resets);
      EXPECT_EQ(GetQueuedCount(driver_test, kTestIntEpAddr), 1u);
    }

    // Verify interrupt notifications still function after recovery.
    ASSERT_NO_FATAL_FAILURE(SendNetworkConnectionNotification(driver_test, true));
    RunUntilEvent(driver_test, [&] {
      return GetQueuedCount(driver_test, kTestRxEpAddr) == usb_cdc_ecm::UsbCdcEcm::kMaxRxRequests;
    });

    ASSERT_OK(driver_test.StopDriver().status_value());
  }

  // 3. Failed interrupt ResetEndpoint (ZX_ERR_IO, ZX_ERR_NOT_SUPPORTED, ZX_ERR_IO_NOT_PRESENT)
  // stops requeuing interrupt requests.
  for (const auto& [reset_err, int_err] : {
           std::pair{ZX_ERR_IO, ZX_ERR_IO_REFUSED},
           std::pair{ZX_ERR_NOT_SUPPORTED, ZX_ERR_IO_INVALID},
           std::pair{ZX_ERR_IO_NOT_PRESENT, ZX_ERR_IO_REFUSED},
       }) {
    SCOPED_TRACE(std::string("INT ResetEndpoint fail ") + zx_status_get_string(reset_err));
    DriverTest driver_test;
    ASSERT_OK(driver_test.StartDriver().status_value());
    RunUntilEvent(driver_test, [&] { return GetQueuedCount(driver_test, kTestIntEpAddr) == 1u; });

    driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      env.usb_fidl_server().set_reset_endpoint_status(reset_err);
    });

    const size_t prev_total = GetTotalQueuedCount(driver_test, kTestIntEpAddr);
    bool completed = false;
    driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
      completed = env.usb_fidl_server().Endpoint(kTestIntEpAddr).CompleteNext(int_err);
    });
    ASSERT_TRUE(completed);
    FlushDriverAndEnv(driver_test);

    EXPECT_EQ(GetResetEndpointCount(driver_test, kTestIntEpAddr), 1u);
    EXPECT_EQ(GetTotalQueuedCount(driver_test, kTestIntEpAddr), prev_total);
    EXPECT_EQ(GetQueuedCount(driver_test, kTestIntEpAddr), 0u);

    ASSERT_OK(driver_test.StopDriver().status_value());
  }
}

TEST_F(UsbCdcEcmDriverTest, ReadCompleteBatchTrailingOkAfterCancelExhaustionStaysOnline) {
  constexpr size_t kRxPoolSize = usb_cdc_ecm::UsbCdcEcm::kMaxRxRequests;
  usb_cdc_ecm::UsbCdcEcm* drv = driver_test().driver();

  RecordedEthernetIfcState ifc_state;
  ethernet_ifc_protocol_t ifc = RecordingEthernetIfc(&ifc_state);
  auto stop_eth = fit::defer([drv] { drv->EthernetImplStop(); });
  ASSERT_OK(drv->EthernetImplStart(&ifc));
  ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(true));
  RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestRxEpAddr) == kRxPoolSize; });
  ASSERT_EQ(ifc_state.status_history, (std::vector<uint32_t>{0u, ETHERNET_STATUS_ONLINE}));

  // 1. Exhaust all 64 RX buffers in a single batch [ZX_ERR_CANCELED, ZX_OK(frame), ZX_OK, ...]:
  // all buffers must park without delivering the trailing ZX_OK frame and without flipping online_
  // false.
  {
    const size_t prev_total = TotalQueuedCount(kTestRxEpAddr);
    std::vector<CompletionSpec> batch;
    batch.reserve(kRxPoolSize);
    batch.push_back(CompletionSpec::Status(ZX_ERR_CANCELED));
    batch.push_back(CompletionSpec::Data(ZX_OK, std::vector<uint8_t>{0xaa, 0xbb, 0xcc}));
    for (size_t i = 2; i < kRxPoolSize; ++i) {
      batch.push_back(CompletionSpec::Status(ZX_OK));
    }
    ASSERT_TRUE(CompleteBatch(kTestRxEpAddr, batch));
    FlushDriverAndEnv(driver_test());

    EXPECT_EQ(TotalQueuedCount(kTestRxEpAddr), prev_total);
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), 0u);
    EXPECT_TRUE(ifc_state.received_frames.empty());
    EXPECT_EQ(ifc_state.status_history, (std::vector<uint32_t>{0u, ETHERNET_STATUS_ONLINE}));
  }

  // Re-binding EthernetImpl confirms online_ remained true.
  drv->EthernetImplStop();
  ASSERT_OK(drv->EthernetImplStart(&ifc));
  EXPECT_EQ(ifc_state.status_history,
            (std::vector<uint32_t>{0u, ETHERNET_STATUS_ONLINE, ETHERNET_STATUS_ONLINE}));

  // Duplicate online notification re-arms all 64 parked RX buffers without emitting a duplicate
  // online status callback.
  ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(true));
  RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestRxEpAddr) == kRxPoolSize; });
  EXPECT_EQ(ifc_state.status_history.size(), 3u);

  // 2. Also verify parking kRxPoolSize - 2 buffers with ZX_ERR_CANCELED followed by a final
  // 2-entry batch [ZX_ERR_CANCELED, ZX_OK(frame)] parks the remaining buffers while staying online.
  {
    ASSERT_TRUE(CompleteBatch(
        kTestRxEpAddr,
        std::vector<CompletionSpec>(kRxPoolSize - 2, CompletionSpec::Status(ZX_ERR_CANCELED))));
    FlushDriverAndEnv(driver_test());
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), 2u);

    const size_t prev_total = TotalQueuedCount(kTestRxEpAddr);
    ASSERT_TRUE(CompleteBatch(kTestRxEpAddr,
                              {
                                  CompletionSpec::Status(ZX_ERR_CANCELED),
                                  CompletionSpec::Data(ZX_OK, std::vector<uint8_t>{0xde, 0xad}),
                              }));
    FlushDriverAndEnv(driver_test());
    EXPECT_EQ(TotalQueuedCount(kTestRxEpAddr), prev_total);
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), 0u);
    EXPECT_TRUE(ifc_state.received_frames.empty());
    EXPECT_EQ(ifc_state.status_history.size(), 3u);
  }
}

TEST_F(UsbCdcEcmDriverTest, ReadCompleteMixedOkAndBadStateBatchKeepsBadStateParked) {
  constexpr size_t kRxPoolSize = usb_cdc_ecm::UsbCdcEcm::kMaxRxRequests;
  usb_cdc_ecm::UsbCdcEcm* drv = driver_test().driver();

  RecordedEthernetIfcState ifc_state;
  ethernet_ifc_protocol_t ifc = RecordingEthernetIfc(&ifc_state);
  auto stop_eth = fit::defer([drv] { drv->EthernetImplStop(); });
  ASSERT_OK(drv->EthernetImplStart(&ifc));
  ASSERT_NO_FATAL_FAILURE(SendNetworkConnection(true));
  RunUntilEvent(driver_test(), [&] { return QueuedCount(kTestRxEpAddr) == kRxPoolSize; });
  ASSERT_EQ(ifc_state.status_history, (std::vector<uint32_t>{0u, ETHERNET_STATUS_ONLINE}));

  // 1. Mixed [ZX_OK, ZX_ERR_BAD_STATE] batch delivers the ZX_OK frame and requeues only the ZX_OK
  // request, leaving the ZX_ERR_BAD_STATE request parked rather than immediately re-arming it.
  const std::vector<uint8_t> frame1 = {0x11, 0x22, 0x33, 0x44};
  {
    const size_t prev_total = TotalQueuedCount(kTestRxEpAddr);
    ASSERT_TRUE(CompleteBatch(kTestRxEpAddr, {
                                                 CompletionSpec::Data(ZX_OK, frame1),
                                                 CompletionSpec::Status(ZX_ERR_BAD_STATE),
                                             }));
    RunUntilEvent(driver_test(), [&] { return TotalQueuedCount(kTestRxEpAddr) == prev_total + 1; });
    FlushDriverAndEnv(driver_test());

    ASSERT_EQ(ifc_state.received_frames.size(), 1u);
    EXPECT_EQ(ifc_state.received_frames[0], frame1);
    EXPECT_EQ(TotalQueuedCount(kTestRxEpAddr), prev_total + 1);
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), kRxPoolSize - 1);
    EXPECT_EQ(ifc_state.status_history, (std::vector<uint32_t>{0u, ETHERNET_STATUS_ONLINE}));
  }

  // A subsequent healthy ZX_OK completion while online re-arms the parked buffer (requeuing 2).
  const std::vector<uint8_t> frame2 = {0x55, 0x66, 0x77, 0x88};
  {
    const size_t prev_total = TotalQueuedCount(kTestRxEpAddr);
    ASSERT_TRUE(CompleteNext(kTestRxEpAddr, ZX_OK, frame2));
    RunUntilEvent(driver_test(), [&] { return TotalQueuedCount(kTestRxEpAddr) == prev_total + 2; });
    ASSERT_EQ(ifc_state.received_frames.size(), 2u);
    EXPECT_EQ(ifc_state.received_frames[1], frame2);
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), kRxPoolSize);
    EXPECT_EQ(ifc_state.status_history, (std::vector<uint32_t>{0u, ETHERNET_STATUS_ONLINE}));
  }

  // 2. Reverse-order [ZX_ERR_BAD_STATE, ZX_OK] batch must likewise keep the ZX_ERR_BAD_STATE
  // buffer parked rather than letting the trailing ZX_OK re-arm it in the same batch.
  const std::vector<uint8_t> frame3 = {0x99, 0xaa, 0xbb, 0xcc};
  {
    const size_t prev_total = TotalQueuedCount(kTestRxEpAddr);
    ASSERT_TRUE(CompleteBatch(kTestRxEpAddr, {
                                                 CompletionSpec::Status(ZX_ERR_BAD_STATE),
                                                 CompletionSpec::Data(ZX_OK, frame3),
                                             }));
    RunUntilEvent(driver_test(), [&] { return TotalQueuedCount(kTestRxEpAddr) == prev_total + 1; });
    FlushDriverAndEnv(driver_test());

    ASSERT_EQ(ifc_state.received_frames.size(), 3u);
    EXPECT_EQ(ifc_state.received_frames[2], frame3);
    EXPECT_EQ(TotalQueuedCount(kTestRxEpAddr), prev_total + 1);
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), kRxPoolSize - 1);
    EXPECT_EQ(ifc_state.status_history, (std::vector<uint32_t>{0u, ETHERNET_STATUS_ONLINE}));
  }

  // A subsequent healthy ZX_OK completion re-arms the parked buffer back to kRxPoolSize.
  const std::vector<uint8_t> frame4 = {0xdd, 0xee, 0xff, 0x00};
  {
    const size_t prev_total = TotalQueuedCount(kTestRxEpAddr);
    ASSERT_TRUE(CompleteNext(kTestRxEpAddr, ZX_OK, frame4));
    RunUntilEvent(driver_test(), [&] { return TotalQueuedCount(kTestRxEpAddr) == prev_total + 2; });
    ASSERT_EQ(ifc_state.received_frames.size(), 4u);
    EXPECT_EQ(ifc_state.received_frames[3], frame4);
    EXPECT_EQ(QueuedCount(kTestRxEpAddr), kRxPoolSize);
    EXPECT_EQ(ifc_state.status_history, (std::vector<uint32_t>{0u, ETHERNET_STATUS_ONLINE}));
  }
}

TEST(UsbCdcEcmStartTest, DrainPendingTxPreservesFifoOrderWithReentrantAndConcurrentTx) {
  constexpr uint16_t kStandardMtu = 1500;
  constexpr size_t kTxPoolSize = 32768 / kStandardMtu;  // 21 requests

  // Subcase 1: DrainPendingTx drains [F1, F2, F3] while free TX requests remain available, and
  // re-entrant EthernetImplQueueTx calls inside F1's and F2's completion callbacks submit F4 and
  // F5. SendRequestLocked must preserve exact wire FIFO order [F1, F2, F3, F4, F5].
  {
    SCOPED_TRACE("free TX pool with re-entrant DrainPendingTx callbacks");
    const std::vector<uint8_t> p0 = {0x00, 0x00};
    const std::vector<uint8_t> p1 = {0x01, 0x01};
    const std::vector<uint8_t> p2 = {0x02, 0x02};
    const std::vector<uint8_t> p3 = {0x03, 0x03};
    const std::vector<uint8_t> p4 = {0x04, 0x04};
    const std::vector<uint8_t> p5 = {0x05, 0x05};

    TestTxFrame f0, f1, f2, f3, f4, f5;
    TxTestHarness harness(kStandardMtu);
    ASSERT_NO_FATAL_FAILURE(harness.Start());

    ASSERT_NO_FATAL_FAILURE(
        QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &f0, p0.data(), p0.size()));
    ASSERT_TRUE(f0.status.has_value());
    EXPECT_OK(f0.status.value());
    RunUntilEvent(harness.driver_test, [&] { return harness.QueuedTx() == 1u; });

    struct ReentrantCtx {
      usb_cdc_ecm::UsbCdcEcm* drv;
      size_t netbuf_size;
      TestTxFrame* outer_frame;
      TestTxFrame* inner_frame;
      const std::vector<uint8_t>* inner_payload;
    };
    ReentrantCtx ctx1 = {
        .drv = harness.drv(),
        .netbuf_size = harness.info.netbuf_size,
        .outer_frame = &f1,
        .inner_frame = &f4,
        .inner_payload = &p4,
    };
    ReentrantCtx ctx2 = {
        .drv = harness.drv(),
        .netbuf_size = harness.info.netbuf_size,
        .outer_frame = &f2,
        .inner_frame = &f5,
        .inner_payload = &p5,
    };
    auto reentrant_cb = [](void* cookie, zx_status_t status, ethernet_netbuf_t*) {
      auto* ctx = static_cast<ReentrantCtx*>(cookie);
      ctx->outer_frame->status = status;
      QueueTestTxFrame(ctx->drv, ctx->netbuf_size, ctx->inner_frame, ctx->inner_payload->data(),
                       ctx->inner_payload->size());
    };

    // Enqueue [F1, F2, F3] into pending_tx_queue_ during ResetTxEndpoint() while 20 TX requests are
    // free in tx_ep_.
    harness.SetOnResetEndpoint([&](uint8_t ep_addr) {
      if (ep_addr != kTestTxEpAddr) {
        return;
      }
      QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &f1, p1.data(), p1.size(),
                       reentrant_cb, &ctx1);
      QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &f2, p2.data(), p2.size(),
                       reentrant_cb, &ctx2);
      QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &f3, p3.data(), p3.size());
    });

    ASSERT_TRUE(harness.CompleteNextTx(ZX_ERR_IO_REFUSED));
    RunUntilEvent(harness.driver_test, [&] {
      return f1.status.has_value() && f2.status.has_value() && f3.status.has_value() &&
             f4.status.has_value() && f5.status.has_value() && harness.QueuedTx() == 5u;
    });
    harness.ClearResetHook();

    ASSERT_TRUE(f1.status.has_value());
    ASSERT_TRUE(f2.status.has_value());
    ASSERT_TRUE(f3.status.has_value());
    ASSERT_TRUE(f4.status.has_value());
    ASSERT_TRUE(f5.status.has_value());
    EXPECT_OK(f1.status.value());
    EXPECT_OK(f2.status.value());
    EXPECT_OK(f3.status.value());
    EXPECT_OK(f4.status.value());
    EXPECT_OK(f5.status.value());

    zx::result<std::vector<std::vector<uint8_t>>> wire_order = harness.ReadAllQueuedTxData();
    ASSERT_OK(wire_order.status_value());
    EXPECT_EQ(*wire_order, (std::vector<std::vector<uint8_t>>{p1, p2, p3, p4, p5}));

    ASSERT_NO_FATAL_FAILURE(harness.StopDriver());
  }

  // Subcase 2: Pool exhausted (21 TX requests in flight) with [F1, F2, F3] pending; completing 2
  // requests drains [F1, F2] while F3 stays pending, and F1's re-entrant callback submits F4 which
  // must queue behind F3 so wire order is strictly [P4..P20, F1, F2, F3, F4].
  {
    SCOPED_TRACE("exhausted TX pool with re-entrant DrainPendingTx callback");
    TxTestHarness harness(kStandardMtu);
    ASSERT_NO_FATAL_FAILURE(harness.Start());

    std::vector<std::vector<uint8_t>> filler_payloads(kTxPoolSize);
    std::vector<TestTxFrame> filler_frames(kTxPoolSize);
    for (size_t i = 0; i < kTxPoolSize; ++i) {
      filler_payloads[i] = {0x80, static_cast<uint8_t>(i)};
      ASSERT_NO_FATAL_FAILURE(QueueTestTxFrame(harness.drv(), harness.info.netbuf_size,
                                               &filler_frames[i], filler_payloads[i].data(),
                                               filler_payloads[i].size()));
      const std::optional<zx_status_t> filler_status = filler_frames[i].status;
      ASSERT_TRUE(filler_status.has_value());
      EXPECT_OK(filler_status.value());
    }
    RunUntilEvent(harness.driver_test, [&] { return harness.QueuedTx() == kTxPoolSize; });

    const std::vector<uint8_t> p1 = {0x11, 0x01};
    const std::vector<uint8_t> p2 = {0x11, 0x02};
    const std::vector<uint8_t> p3 = {0x11, 0x03};
    const std::vector<uint8_t> p4 = {0x11, 0x04};
    TestTxFrame f1, f2, f3, f4;

    struct ReentrantCtx {
      usb_cdc_ecm::UsbCdcEcm* drv;
      size_t netbuf_size;
      TestTxFrame* f1;
      TestTxFrame* f4;
      const std::vector<uint8_t>* p4;
    } ctx = {
        .drv = harness.drv(),
        .netbuf_size = harness.info.netbuf_size,
        .f1 = &f1,
        .f4 = &f4,
        .p4 = &p4,
    };
    auto reentrant_cb = [](void* cookie, zx_status_t status, ethernet_netbuf_t*) {
      auto* c = static_cast<ReentrantCtx*>(cookie);
      c->f1->status = status;
      QueueTestTxFrame(c->drv, c->netbuf_size, c->f4, c->p4->data(), c->p4->size());
    };

    QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &f1, p1.data(), p1.size(),
                     reentrant_cb, &ctx);
    QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &f2, p2.data(), p2.size());
    QueueTestTxFrame(harness.drv(), harness.info.netbuf_size, &f3, p3.data(), p3.size());
    EXPECT_FALSE(f1.status.has_value());
    EXPECT_FALSE(f2.status.has_value());
    EXPECT_FALSE(f3.status.has_value());

    // Complete 2 filler requests -> drains F1, F2; F1's re-entrant callback pushes F4 behind F3.
    ASSERT_TRUE(harness.CompleteTxBatch({
        CompletionSpec::Status(ZX_OK, 2),
        CompletionSpec::Status(ZX_OK, 2),
    }));
    RunUntilEvent(harness.driver_test, [&] {
      return f1.status.has_value() && f2.status.has_value() && harness.QueuedTx() == kTxPoolSize;
    });
    ASSERT_TRUE(f1.status.has_value());
    ASSERT_TRUE(f2.status.has_value());
    EXPECT_OK(f1.status.value());
    EXPECT_OK(f2.status.value());
    EXPECT_FALSE(f3.status.has_value());
    EXPECT_FALSE(f4.status.has_value());

    // Complete 2 more filler requests -> drains F3, then F4 in strict FIFO order.
    ASSERT_TRUE(harness.CompleteTxBatch({
        CompletionSpec::Status(ZX_OK, 2),
        CompletionSpec::Status(ZX_OK, 2),
    }));
    RunUntilEvent(harness.driver_test, [&] {
      return f3.status.has_value() && f4.status.has_value() && harness.QueuedTx() == kTxPoolSize;
    });
    ASSERT_TRUE(f3.status.has_value());
    ASSERT_TRUE(f4.status.has_value());
    EXPECT_OK(f3.status.value());
    EXPECT_OK(f4.status.value());

    std::vector<std::vector<uint8_t>> expected_wire;
    expected_wire.reserve(kTxPoolSize);
    for (size_t i = 4; i < kTxPoolSize; ++i) {
      expected_wire.push_back(filler_payloads[i]);
    }
    expected_wire.push_back(p1);
    expected_wire.push_back(p2);
    expected_wire.push_back(p3);
    expected_wire.push_back(p4);

    zx::result<std::vector<std::vector<uint8_t>>> wire_order = harness.ReadAllQueuedTxData();
    ASSERT_OK(wire_order.status_value());
    EXPECT_EQ(*wire_order, expected_wire);

    ASSERT_NO_FATAL_FAILURE(harness.StopDriver());
  }
}

TEST(UsbCdcEcmStartTest, SetParamAndResetEndpointHandleFidlTransportPeerClosed) {
  constexpr size_t kRxPoolSize = usb_cdc_ecm::UsbCdcEcm::kMaxRxRequests;
  DriverTest driver_test;
  ASSERT_OK(driver_test.StartDriver().status_value());
  RunUntilEvent(driver_test, [&] { return GetQueuedCount(driver_test, kTestIntEpAddr) == 1u; });

  usb_cdc_ecm::UsbCdcEcm* drv = driver_test.driver();
  std::vector<uint32_t> status_history;
  ethernet_ifc_protocol_t ifc = StatusHistoryEthernetIfc(&status_history);
  auto stop_eth = fit::defer([drv] { drv->EthernetImplStop(); });
  ASSERT_OK(drv->EthernetImplStart(&ifc));
  ASSERT_NO_FATAL_FAILURE(SendNetworkConnectionNotification(driver_test, true));
  RunUntilEvent(driver_test,
                [&] { return GetQueuedCount(driver_test, kTestRxEpAddr) == kRxPoolSize; });

  const uint16_t initial_filter = drv->rx_packet_filter_for_testing();
  driver_test.RunInEnvironmentTypeContext(
      [](UsbCdcEcmTestEnvironment& env) { env.usb_fidl_server().CloseBindings(); });

  EXPECT_STATUS(drv->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 1, nullptr, 0),
                ZX_ERR_PEER_CLOSED);
  EXPECT_EQ(drv->rx_packet_filter_for_testing(), initial_filter);

  const size_t prev_rx_total = GetTotalQueuedCount(driver_test, kTestRxEpAddr);
  const size_t prev_int_total = GetTotalQueuedCount(driver_test, kTestIntEpAddr);
  bool rx_completed = false;
  bool int_completed = false;
  driver_test.RunInEnvironmentTypeContext([&](UsbCdcEcmTestEnvironment& env) {
    rx_completed = env.usb_fidl_server().Endpoint(kTestRxEpAddr).CompleteNext(ZX_ERR_IO_REFUSED);
    int_completed = env.usb_fidl_server().Endpoint(kTestIntEpAddr).CompleteNext(ZX_ERR_IO_REFUSED);
  });
  ASSERT_TRUE(rx_completed);
  ASSERT_TRUE(int_completed);
  FlushDriverAndEnv(driver_test);

  EXPECT_EQ(GetTotalQueuedCount(driver_test, kTestRxEpAddr), prev_rx_total);
  EXPECT_EQ(GetQueuedCount(driver_test, kTestRxEpAddr), kRxPoolSize - 1);
  EXPECT_EQ(GetTotalQueuedCount(driver_test, kTestIntEpAddr), prev_int_total);
  EXPECT_EQ(GetQueuedCount(driver_test, kTestIntEpAddr), 0u);

  stop_eth.call();
  ASSERT_OK(driver_test.StopDriver().status_value());
}

}  // namespace
