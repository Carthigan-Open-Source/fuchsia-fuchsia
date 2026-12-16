// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/fit/defer.h>

#include <cstring>

#include "src/devices/usb/drivers/usb-peripheral/config-parser.h"
#include "src/devices/usb/drivers/usb-peripheral/usb-peripheral-test-harness.h"

namespace usb_peripheral::test {
namespace {

TEST_F(UsbPeripheralFunctionTest, ConfigureAndRouteFidlCalls) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  zx::result fake_function_result = BindFakeFunction();
  ASSERT_OK(fake_function_result);
  auto [fake_function, fake_function_endpoint] = std::move(fake_function_result.value());

  fidl::WireResult alloc_res = function_client->AllocResources(1, {}, {});
  ASSERT_TRUE(alloc_res.ok()) << alloc_res.status_string();
  ASSERT_TRUE(alloc_res->is_ok()) << zx_status_get_string(alloc_res->error_value());
  uint8_t interface_num = alloc_res->value()->interface_nums[0];

  // Valid descriptors for ValidateFunction (we pass UMS's descriptors)
  usb_interface_info_descriptor_t intf_desc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = interface_num,
      .b_alternate_setting = 0,
      .b_num_endpoints = 0,
      .b_interface_class = 8,
      .b_interface_sub_class = 6,
      .b_interface_protocol = 80,
      .i_interface = 0,
  };

  std::vector<uint8_t> descriptors(sizeof(intf_desc));
  memcpy(descriptors.data(), &intf_desc, sizeof(intf_desc));

  fidl::WireResult configure_res = function_client->Configure(
      fidl::VectorView<uint8_t>::FromExternal(descriptors.data(), descriptors.size()),
      std::move(fake_function_endpoint));

  ASSERT_TRUE(configure_res.ok()) << configure_res.status_string();
  ASSERT_TRUE(configure_res->is_ok());

  // Controller starts when all functions are registered.
  ExpectControllerStarted(true);

  ExpectState(UsbPeripheral::DeviceState::kPeripheralReady);

  ASSERT_OK(dci()->SetConnected(true).status());

  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  fidl::Arena arena;
  std::vector<uint8_t> unused;

  // Test SetConfigured via standard endpoint request
  fdescriptor::wire::UsbSetup setup;
  setup.bm_request_type = fdescriptor::EndpointDirection::kOut |
                          fdescriptor::RequestRecipient::kDevice |
                          fdescriptor::RequestType::kStandard;
  setup.b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration);
  setup.w_value = 1;  // Configuration 1
  setup.w_index = interface_num;
  setup.w_length = 0;

  fidl::WireUnownedResult config_res =
      dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));
  EXPECT_TRUE(config_res.ok()) << config_res.FormatDescription();
  ASSERT_OK(config_res.value());

  fake_function->WaitUntilCalled();
  EXPECT_TRUE(fake_function->set_configured_called());
  EXPECT_TRUE(fake_function->configured());

  // Test Control via provided endpoint request.
  setup.bm_request_type = fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn);
  setup.b_request = 0xAA;
  setup.w_value = 0x01;
  setup.w_index = 0x02;
  setup.w_length = 3;
  fidl::WireUnownedResult control_res =
      dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));

  EXPECT_TRUE(control_res.ok()) << control_res.FormatDescription();
  ASSERT_OK(control_res.value());

  fake_function->WaitUntilCalled();
  EXPECT_TRUE(fake_function->control_called());
  EXPECT_EQ(0xAA, fake_function->control_req());

  // Test SetInterface via standard endpoint request
  setup.bm_request_type = fdescriptor::EndpointDirection::kOut |
                          fdescriptor::RequestRecipient::kInterface |
                          fdescriptor::RequestType::kStandard;
  setup.b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface);
  setup.w_value = 1;  // Alt setting 1
  setup.w_index = interface_num;
  setup.w_length = 0;

  fidl::WireUnownedResult intf_res =
      dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));
  ASSERT_TRUE(intf_res->is_ok()) << intf_res.FormatDescription();
  ASSERT_OK(intf_res.value());
  fake_function->WaitUntilCalled();

  EXPECT_TRUE(fake_function->set_interface_called());
  EXPECT_EQ(interface_num, fake_function->interface());
  EXPECT_EQ(1, fake_function->alt_setting());
}

// Test that a repeated SetConfiguration request for the same configuration ID
// forces the function driver to transition through an unconfigured (false)
// state. In compliance with the USB 2.0 specification (section 9.1.1.5), this
// unconfigured transition ensures that all endpoints and interface state are
// reset to default values.
TEST_F(UsbPeripheralFunctionTest, RepeatedSetConfigurationResetsFunction) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  zx::result fake_function_result = BindFakeFunction();
  ASSERT_OK(fake_function_result);
  auto [fake_function, fake_function_endpoint] = std::move(fake_function_result.value());

  fidl::WireResult alloc_res = function_client->AllocResources(1, {}, {});
  ASSERT_TRUE(alloc_res.ok()) << alloc_res.status_string();
  ASSERT_TRUE(alloc_res->is_ok()) << zx_status_get_string(alloc_res->error_value());
  uint8_t interface_num = alloc_res->value()->interface_nums[0];

  // Valid descriptors for ValidateFunction (we pass UMS's descriptors)
  usb_interface_info_descriptor_t intf_desc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = interface_num,
      .b_alternate_setting = 0,
      .b_num_endpoints = 0,
      .b_interface_class = 8,
      .b_interface_sub_class = 6,
      .b_interface_protocol = 80,
      .i_interface = 0,
  };

  std::vector<uint8_t> descriptors(sizeof(intf_desc));
  memcpy(descriptors.data(), &intf_desc, sizeof(intf_desc));

  fidl::WireResult configure_res = function_client->Configure(
      fidl::VectorView<uint8_t>::FromExternal(descriptors.data(), descriptors.size()),
      std::move(fake_function_endpoint));

  ASSERT_TRUE(configure_res.ok()) << configure_res.status_string();
  ASSERT_TRUE(configure_res->is_ok());

  // Controller starts when all functions are registered.
  ExpectControllerStarted(true);

  ExpectState(UsbPeripheral::DeviceState::kPeripheralReady);

  ASSERT_OK(dci()->SetConnected(true).status());

  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  fidl::Arena arena;
  std::vector<uint8_t> unused;

  // Test SetConfigured via standard endpoint request
  fdescriptor::wire::UsbSetup setup;
  setup.bm_request_type = fdescriptor::EndpointDirection::kOut |
                          fdescriptor::RequestRecipient::kDevice |
                          fdescriptor::RequestType::kStandard;
  setup.b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration);
  setup.w_value = 1;  // Configuration 1
  setup.w_index = interface_num;
  setup.w_length = 0;

  fidl::WireUnownedResult config_res =
      dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));
  EXPECT_TRUE(config_res.ok()) << config_res.FormatDescription();
  ASSERT_OK(config_res.value());

  EXPECT_TRUE(fake_function->set_configured_called());
  EXPECT_TRUE(fake_function->configured());
  ASSERT_EQ(fake_function->configured_history().size(), 1u);
  EXPECT_TRUE(fake_function->configured_history()[0]);

  // Test repeated SetConfiguration request causes unconfigure/reconfigure transition.
  fake_function->clear_set_configured_called();
  fidl::WireUnownedResult config_res2 =
      dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));
  EXPECT_TRUE(config_res2.ok()) << config_res2.FormatDescription();
  ASSERT_OK(config_res2.value());

  EXPECT_TRUE(fake_function->set_configured_called());
  EXPECT_TRUE(fake_function->configured());
  ASSERT_EQ(fake_function->configured_history().size(), 3u);
  EXPECT_FALSE(fake_function->configured_history()[1]);
  EXPECT_TRUE(fake_function->configured_history()[2]);
}

TEST_F(UsbPeripheralFunctionTest, ClearFunctionsWaitsForTeardown) {
  zx::result peripheral_client_result = ConnectPeripheral();
  ASSERT_OK(peripheral_client_result);
  auto peripheral_client = std::move(peripheral_client_result.value());

  zx::result endpoints = fidl::CreateEndpoints<fperipheral::Events>();
  ASSERT_OK(endpoints);

  FakeEvents fake_events;
  fake_events.Bind(std::move(endpoints->server));

  auto set_listener_res = peripheral_client->SetStateChangeListener(std::move(endpoints->client));
  ASSERT_TRUE(set_listener_res.ok()) << set_listener_res.FormatDescription();

  // Add a function so there is something to clear.
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  zx::result fake_function_result = BindFakeFunction();
  ASSERT_OK(fake_function_result);
  auto [fake_function, fake_function_endpoint] = std::move(fake_function_result.value());

  fidl::WireResult alloc_res = function_client->AllocResources(1, {}, {});
  ASSERT_TRUE(alloc_res.ok()) << alloc_res.FormatDescription();
  ASSERT_OK(alloc_res.value());
  uint8_t interface_num = alloc_res->value()->interface_nums[0];

  usb_interface_info_descriptor_t intf_desc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = interface_num,
      .b_alternate_setting = 0,
      .b_num_endpoints = 0,
      .b_interface_class = 8,
      .b_interface_sub_class = 6,
      .b_interface_protocol = 80,
      .i_interface = 0,
  };
  std::vector<uint8_t> descriptors(sizeof(intf_desc));
  memcpy(descriptors.data(), &intf_desc, sizeof(intf_desc));

  fidl::WireResult configure_res = function_client->Configure(
      fidl::VectorView<uint8_t>::FromExternal(descriptors.data(), descriptors.size()),
      std::move(fake_function_endpoint));
  ASSERT_TRUE(configure_res.ok()) << configure_res.FormatDescription();
  ASSERT_OK(configure_res.value());

  // Clear functions and wait for event.
  auto clear_res = peripheral_client->ClearFunctions();
  ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();

  // Wait for async teardown to complete.
  this->dut().runtime().RunUntilIdle();

  // DCI should be stopped.
  ExpectControllerStarted(false);

  // 2. State should be back to kNoConfiguration.
  ExpectState(UsbPeripheral::DeviceState::kNoConfiguration);

  fake_events.WaitUntilCleared(this->dut().runtime());
  fake_events.Unbind();
}

TEST_F(UsbPeripheralFunctionTest, ClearFunctionsFreesFunctionStringsAndKeepsDeviceIdentity) {
  zx::result peripheral_client_result = ConnectPeripheral();
  ASSERT_OK(peripheral_client_result);
  auto peripheral_client = std::move(peripheral_client_result.value());

  zx::result endpoints = fidl::CreateEndpoints<fperipheral::Events>();
  ASSERT_OK(endpoints);
  FakeEvents fake_events;
  fake_events.Bind(std::move(endpoints->server));
  auto set_listener_res = peripheral_client->SetStateChangeListener(std::move(endpoints->client));
  ASSERT_TRUE(set_listener_res.ok()) << set_listener_res.FormatDescription();

  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  zx::result fake_function_result = BindFakeFunction();
  ASSERT_OK(fake_function_result);
  auto [fake_function, fake_function_endpoint] = std::move(fake_function_result.value());

  // The function allocates its own interface string on top of the 3 device strings.
  fidl::Arena arena;
  auto strings = fidl::VectorView<fidl::StringView>(arena, 1);
  strings[0] = fidl::StringView(arena, "function_string");
  fidl::WireResult alloc_res = function_client->AllocResources(1, {}, strings);
  ASSERT_TRUE(alloc_res.ok()) << alloc_res.FormatDescription();
  ASSERT_OK(alloc_res.value());
  this->dut().RunInDriverContext(
      [](UsbPeripheral& driver) { EXPECT_EQ(driver.allocated_strings_count_for_testing(), 4u); });

  usb_interface_info_descriptor_t intf_desc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = alloc_res->value()->interface_nums[0],
      .b_alternate_setting = 0,
      .b_num_endpoints = 0,
      .b_interface_class = 8,
      .b_interface_sub_class = 6,
      .b_interface_protocol = 80,
      .i_interface = alloc_res->value()->string_indices[0],
  };
  std::vector<uint8_t> descriptors(sizeof(intf_desc));
  memcpy(descriptors.data(), &intf_desc, sizeof(intf_desc));
  fidl::WireResult configure_res = function_client->Configure(
      fidl::VectorView<uint8_t>::FromExternal(descriptors.data(), descriptors.size()),
      std::move(fake_function_endpoint));
  ASSERT_TRUE(configure_res.ok()) << configure_res.FormatDescription();
  ASSERT_OK(configure_res.value());

  auto clear_res = peripheral_client->ClearFunctions();
  ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();
  fake_events.WaitUntilCleared(this->dut().runtime());

  // The function string and the function-derived product string are freed; manufacturer and
  // serial remain.
  this->dut().RunInDriverContext(
      [](UsbPeripheral& driver) { EXPECT_EQ(driver.allocated_strings_count_for_testing(), 2u); });
  auto get_res = peripheral_client->GetConfiguration();
  ASSERT_TRUE(get_res.ok()) << get_res.FormatDescription();
  ASSERT_TRUE(get_res->is_ok());
  EXPECT_TRUE(get_res->value()->config_descriptors.empty());
  const auto& desc = get_res->value()->device_desc;
  EXPECT_EQ(desc.b_num_configurations, 0);
  EXPECT_EQ(desc.id_vendor, GOOGLE_USB_VID);
  EXPECT_EQ(desc.id_product, 0);
  EXPECT_TRUE(desc.product.empty());
  EXPECT_EQ(std::string_view(desc.manufacturer.data(), desc.manufacturer.size()), kManufacturer);
  EXPECT_EQ(std::string_view(desc.serial.data(), desc.serial.size()), kSerialNumber);

  fake_events.Unbind();
}

TEST_F(UsbPeripheralFunctionTest, ConfigureFailsIfInterfaceNotAllocated) {
  ExpectControllerStarted(false);

  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  zx::result fake_function_result = BindFakeFunction();
  ASSERT_OK(fake_function_result);
  auto [fake_function, fake_function_endpoint] = std::move(fake_function_result.value());

  // We use an interface number that hasn't been allocated (0, by default in descriptors).
  usb_interface_info_descriptor_t intf_desc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = 0,
      .b_alternate_setting = 0,
      .b_num_endpoints = 0,
      .b_interface_class = 8,
      .b_interface_sub_class = 6,
      .b_interface_protocol = 80,
      .i_interface = 0,
  };

  std::vector<uint8_t> descriptors(sizeof(intf_desc));
  memcpy(descriptors.data(), &intf_desc, sizeof(intf_desc));

  fidl::WireResult configure_res = function_client->Configure(
      fidl::VectorView<uint8_t>::FromExternal(descriptors.data(), descriptors.size()),
      std::move(fake_function_endpoint));

  ASSERT_TRUE(configure_res.ok()) << configure_res.FormatDescription();
  EXPECT_STATUS(configure_res.value(), ZX_ERR_INVALID_ARGS);
}

TEST_F(UsbPeripheralFunctionTest, ConfigureFailsIfAlreadyBound) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  zx::result fake_function_result = BindFakeFunction();
  ASSERT_OK(fake_function_result);
  auto [fake_function, fake_function_endpoint] = std::move(fake_function_result.value());

  fidl::WireResult alloc_res = function_client->AllocResources(1, {}, {});
  ASSERT_TRUE(alloc_res.ok()) << alloc_res.status_string();
  ASSERT_TRUE(alloc_res->is_ok()) << zx_status_get_string(alloc_res->error_value());
  uint8_t interface_num = alloc_res->value()->interface_nums[0];

  usb_interface_info_descriptor_t intf_desc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = interface_num,
      .b_alternate_setting = 0,
      .b_num_endpoints = 0,
      .b_interface_class = 8,
      .b_interface_sub_class = 6,
      .b_interface_protocol = 80,
      .i_interface = 0,
  };

  std::vector<uint8_t> descriptors(sizeof(intf_desc));
  memcpy(descriptors.data(), &intf_desc, sizeof(intf_desc));

  // First call should succeed
  fidl::WireResult configure_res = function_client->Configure(
      fidl::VectorView<uint8_t>::FromExternal(descriptors.data(), descriptors.size()),
      std::move(fake_function_endpoint));
  ASSERT_TRUE(configure_res.ok()) << configure_res.FormatDescription();
  ASSERT_OK(configure_res.value());

  // Second call with a new endpoint should fail with ZX_ERR_ALREADY_BOUND.
  // The driver is already in kPeripheralReady because the first function was configured.
  ExpectState(UsbPeripheral::DeviceState::kPeripheralReady);
  zx::result endpoints = fidl::CreateEndpoints<ffunction::UsbFunctionInterface>();
  ASSERT_OK(endpoints);
  auto second_fake = std::make_shared<FakeUsbFunction>();
  second_fake->Bind(dut().runtime().StartBackgroundDispatcher(), std::move(endpoints->server));
  auto second_fake_endpoint = std::move(endpoints->client);
  ExpectState(UsbPeripheral::DeviceState::kPeripheralReady);

  fidl::WireResult second_configure_res = function_client->Configure(
      fidl::VectorView<uint8_t>::FromExternal(descriptors.data(), descriptors.size()),
      std::move(second_fake_endpoint));

  ASSERT_TRUE(second_configure_res.ok()) << second_configure_res.FormatDescription();
  EXPECT_STATUS(second_configure_res.value(), ZX_ERR_ALREADY_BOUND);
}

TEST_F(UsbPeripheralFunctionTest, ConnectToEndpointFailsIfEpNotAllocated) {
  ExpectControllerStarted(false);

  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  auto ep_endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
  // Try to connect to endpoint 1 (which hasn't been allocated).
  fidl::WireResult connect_res =
      function_client->ConnectToEndpoint(1, std::move(ep_endpoints.server));
  ASSERT_TRUE(connect_res.ok()) << connect_res.FormatDescription();
  EXPECT_STATUS(connect_res.value(), ZX_ERR_NOT_FOUND);
}

TEST_F(UsbPeripheralFunctionTest, ConnectToEndpointSuccessAndSequencing) {
  ExpectControllerStarted(false);

  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  zx::result fake_function_result = BindFakeFunction();
  ASSERT_OK(fake_function_result);
  auto [fake_function, fake_function_endpoint] = std::move(fake_function_result.value());

  fidl::Arena arena;
  auto endpoints = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
  endpoints[0].direction = fdescriptor::wire::EndpointDirection::kIn;
  endpoints[0].ep_info = BulkEpInfo(arena);
  endpoints[0].max_packet_size = 512;
  auto ep_endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
  endpoints[0].endpoint = std::move(ep_endpoints.server);

  fidl::WireResult alloc_res =
      function_client->AllocResources(1, endpoints, fidl::VectorView<fidl::StringView>());
  ASSERT_TRUE(alloc_res.ok()) << alloc_res.status_string();
  ASSERT_TRUE(alloc_res->is_ok());

  uint8_t ep_addr = alloc_res->value()->endpoint_addrs[0];
  uint8_t interface_num = alloc_res->value()->interface_nums[0];

  usb_interface_info_descriptor_t intf_desc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = interface_num,
      .b_alternate_setting = 0,
      .b_num_endpoints = 1,
      .b_interface_class = 8,
      .b_interface_sub_class = 6,
      .b_interface_protocol = 80,
  };
  usb_endpoint_info_descriptor_t ep_desc = {
      .b_length = sizeof(usb_endpoint_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = ep_addr,
      .bm_attributes = static_cast<uint8_t>(fdescriptor::EndpointType::kBulk),
      .w_max_packet_size = 512,
  };
  std::vector<uint8_t> descriptors(sizeof(intf_desc) + sizeof(ep_desc));
  memcpy(descriptors.data(), &intf_desc, sizeof(intf_desc));
  memcpy(descriptors.data() + sizeof(intf_desc), &ep_desc, sizeof(ep_desc));

  fidl::WireResult configure_res = function_client->Configure(
      fidl::VectorView<uint8_t>::FromExternal(descriptors.data(), descriptors.size()),
      std::move(fake_function_endpoint));
  ASSERT_TRUE(configure_res.ok()) << configure_res.status_string();
  ASSERT_TRUE(configure_res->is_ok());

  auto ep_endpoints2 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  // Try to connect to the allocated endpoint.
  fidl::WireResult connect_res =
      function_client->ConnectToEndpoint(ep_addr, std::move(ep_endpoints2.server));
  ASSERT_TRUE(connect_res.ok()) << connect_res.FormatDescription();
  ASSERT_OK(connect_res.value());

  // Verify [FUNC-1.2]: SetConfigured must not have been called yet.
  EXPECT_FALSE(fake_function->set_configured_called());
}

TEST_F(UsbPeripheralFunctionTest, ConnectToEndpointServerEndCloseOnTeardown) {
  ExpectControllerStarted(false);

  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  zx::result<uint8_t> ep_addr_result = ConfigureDefaultFunction(function_client, arena);
  ASSERT_OK(ep_addr_result);
  uint8_t ep_addr = ep_addr_result.value();

  auto ep_endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
  fidl::WireResult connect_res =
      function_client->ConnectToEndpoint(ep_addr, std::move(ep_endpoints.server));
  ASSERT_TRUE(connect_res.ok()) << connect_res.FormatDescription();
  ASSERT_OK(connect_res.value());

  // Verify the client channel is still connected (peer not closed).
  zx_signals_t observed = 0;
  EXPECT_STATUS(ep_endpoints.client.channel().wait_one(ZX_CHANNEL_PEER_CLOSED,
                                                       zx::time::infinite_past(), &observed),
                ZX_ERR_TIMED_OUT);

  // Stop the controller (which triggers teardown).
  zx::result peripheral_client_result = ConnectPeripheral();
  ASSERT_OK(peripheral_client_result);
  fidl::WireSyncClient<fperipheral::Device> peripheral_client =
      std::move(peripheral_client_result.value());

  FakeEvents fake_events;
  auto event_endpoints = fidl::CreateEndpoints<fperipheral::Events>();
  ASSERT_OK(event_endpoints);
  fake_events.Bind(std::move(event_endpoints->server));

  auto set_listener_res =
      peripheral_client->SetStateChangeListener(std::move(event_endpoints->client));
  ASSERT_TRUE(set_listener_res.ok()) << set_listener_res.FormatDescription();

  fidl::WireResult clear_res = peripheral_client->ClearFunctions();
  ASSERT_TRUE(clear_res.ok()) << clear_res.status_string();

  fake_events.WaitUntilCleared(dut().runtime());

  // Now the endpoint channel peer MUST be closed.
  EXPECT_OK(ep_endpoints.client.channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(),
                                                   &observed));
  EXPECT_TRUE(observed & ZX_CHANNEL_PEER_CLOSED);
}

TEST_F(UsbPeripheralFunctionTest, ConfigureFailsIfDescriptorsMalformed) {
  ExpectControllerStarted(false);

  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  zx::result fake_function_result = BindFakeFunction();
  ASSERT_OK(fake_function_result);
  auto [fake_function, fake_function_endpoint] = std::move(fake_function_result.value());

  fidl::WireResult alloc_res = function_client->AllocResources(1, {}, {});
  ASSERT_TRUE(alloc_res.ok()) << alloc_res.status_string();
  ASSERT_TRUE(alloc_res->is_ok());

  // Pass malformed descriptors (length byte = 5, but sizeof interface is 9).
  usb_interface_info_descriptor_t intf{};
  intf.b_length = 5;  // Invalid! Must be 9.
  intf.b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface);
  std::vector<uint8_t> malformed_descriptors(sizeof(intf));
  std::memcpy(malformed_descriptors.data(), &intf, sizeof(intf));

  fidl::WireResult configure_res =
      function_client->Configure(fidl::VectorView<uint8_t>::FromExternal(
                                     malformed_descriptors.data(), malformed_descriptors.size()),
                                 std::move(fake_function_endpoint));
  ASSERT_TRUE(configure_res.ok()) << configure_res.FormatDescription();
  EXPECT_STATUS(configure_res.value(), ZX_ERR_INVALID_ARGS);
}

TEST_F(UsbPeripheralFunctionTest, DeconfigureClosesEndpointChannels) {
  ExpectControllerStarted(false);

  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  zx::result<uint8_t> ep_addr_result = ConfigureDefaultFunction(function_client, arena);
  ASSERT_OK(ep_addr_result);
  uint8_t ep_addr = ep_addr_result.value();

  auto ep_endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
  fidl::WireResult connect_res =
      function_client->ConnectToEndpoint(ep_addr, std::move(ep_endpoints.server));
  ASSERT_TRUE(connect_res.ok()) << connect_res.FormatDescription();
  ASSERT_OK(connect_res.value());

  // Verify the client channel is still connected (peer not closed).
  zx_signals_t observed = 0;
  EXPECT_STATUS(ep_endpoints.client.channel().wait_one(ZX_CHANNEL_PEER_CLOSED,
                                                       zx::time::infinite_past(), &observed),
                ZX_ERR_TIMED_OUT);

  // Deconfigure
  fidl::WireResult deconfig_res = function_client->Deconfigure();
  ASSERT_TRUE(deconfig_res.ok()) << deconfig_res.FormatDescription();
  ASSERT_OK(deconfig_res.value());

  // Verify the client channel is closed (because deconfigure stops the controller, disabling
  // endpoints).
  EXPECT_OK(ep_endpoints.client.channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(),
                                                   &observed));
  EXPECT_TRUE(observed & ZX_CHANNEL_PEER_CLOSED);
}

TEST_F(UsbPeripheralFunctionTest, ConfigureEndpointFailsIfDescriptorMissing) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  zx::result<uint8_t> configure_result = ConfigureDefaultFunction(function_client, arena);
  ASSERT_OK(configure_result);
  uint8_t ep_addr = configure_result.value();

  // Create configuration WITHOUT descriptor.
  auto config_builder = ffunction::wire::EndpointConfiguration::Builder(arena);
  // Do not call config_builder.descriptor(...)

  auto res = function_client->ConfigureEndpoint(ep_addr, config_builder.Build());
  ASSERT_TRUE(res.ok()) << res.FormatDescription();
  EXPECT_STATUS(res.value(), ZX_ERR_INVALID_ARGS);
}

TEST_F(UsbPeripheralFunctionTest, DeconfigureTrivialSuccessIfNotConfigured) {
  ExpectControllerStarted(false);

  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::WireResult deconfig_res = function_client->Deconfigure();
  ASSERT_TRUE(deconfig_res.ok()) << deconfig_res.FormatDescription();
  ASSERT_TRUE(deconfig_res->is_ok()) << zx_status_get_string(deconfig_res->error_value());
}

TEST_F(UsbPeripheralFunctionTest, AllocResourcesFailsIfInvalidDirection) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  auto endpoints = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
  endpoints[0].direction = static_cast<fdescriptor::wire::EndpointDirection>(99);
  auto ep_endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
  endpoints[0].endpoint = std::move(ep_endpoints.server);

  fidl::WireResult alloc_res = function_client->AllocResources(1, endpoints, {});
  if (alloc_res.ok()) {
    ASSERT_TRUE(alloc_res->is_error());
    EXPECT_STATUS(alloc_res->error_value(), ZX_ERR_INVALID_ARGS);
  } else {
    // If FIDL serialization failed, it's also acceptable validation.
    EXPECT_STATUS(alloc_res.status(), ZX_ERR_INVALID_ARGS);
  }
}

TEST_F(UsbPeripheralFunctionTest, DeconfigureAllowsReconfigure) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  zx::result fake_function_result = BindFakeFunction();
  ASSERT_OK(fake_function_result);
  auto [fake_function, fake_function_endpoint] = std::move(fake_function_result.value());

  fidl::WireResult alloc_res = function_client->AllocResources(1, {}, {});
  ASSERT_TRUE(alloc_res.ok()) << alloc_res.status_string();
  ASSERT_TRUE(alloc_res->is_ok()) << zx_status_get_string(alloc_res->error_value());
  uint8_t interface_num = alloc_res->value()->interface_nums[0];

  usb_interface_info_descriptor_t intf_desc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = interface_num,
      .b_alternate_setting = 0,
      .b_num_endpoints = 0,
      .b_interface_class = 8,
      .b_interface_sub_class = 6,
      .b_interface_protocol = 80,
      .i_interface = 0,
  };

  std::vector<uint8_t> descriptors(sizeof(intf_desc));
  memcpy(descriptors.data(), &intf_desc, sizeof(intf_desc));

  // First Configure
  {
    fidl::WireResult result = function_client->Configure(
        fidl::VectorView<uint8_t>::FromExternal(descriptors.data(), descriptors.size()),
        std::move(fake_function_endpoint));
    ASSERT_TRUE(result.ok()) << result.FormatDescription();
    ASSERT_OK(result.value());
  }
  ExpectState(UsbPeripheral::DeviceState::kPeripheralReady);

  // Deconfigure
  {
    fidl::WireResult result = function_client->Deconfigure();
    ASSERT_TRUE(result.ok()) << result.FormatDescription();
    ASSERT_OK(result.value());
  }
  fake_function->WaitUntilUnbound();
  ExpectState(UsbPeripheral::DeviceState::kWaitForFunctionBind);

  ExpectControllerStarted(false);

  // Now Configure should succeed again with a new endpoint
  fake_function_result = BindFakeFunction();
  ASSERT_OK(fake_function_result);
  auto [new_fake_function, new_fake_function_endpoint] = std::move(fake_function_result.value());

  {
    fidl::WireResult result = function_client->Configure(
        fidl::VectorView<uint8_t>::FromExternal(descriptors.data(), descriptors.size()),
        std::move(new_fake_function_endpoint));
    ASSERT_TRUE(result.ok()) << result.FormatDescription();
    ASSERT_OK(result.value());
  }
  ExpectState(UsbPeripheral::DeviceState::kPeripheralReady);

  ExpectControllerStarted(true);

  // Verify new fake function is called.
  {
    ASSERT_OK(dci()->SetConnected(true).status());
    fdescriptor::wire::UsbSetup setup;
    setup.bm_request_type = fdescriptor::EndpointDirection::kOut |
                            fdescriptor::RequestRecipient::kDevice |
                            fdescriptor::RequestType::kStandard;
    setup.b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration);
    setup.w_value = 1;  // Configuration 1
    setup.w_index = interface_num;
    setup.w_length = 0;
    fidl::Arena arena;
    std::vector<uint8_t> unused;
    fidl::WireResult config_res =
        dci()->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));
    EXPECT_TRUE(config_res.ok()) << config_res.FormatDescription();
    ASSERT_OK(config_res.value());
  }

  new_fake_function->WaitUntilCalled();
  EXPECT_TRUE(new_fake_function->set_configured_called());
  EXPECT_TRUE(new_fake_function->configured());
}

TEST_F(UsbPeripheralFunctionTest, ControllerStoppedOnFunctionClose) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  zx::result fake_function_result = BindFakeFunction();
  ASSERT_OK(fake_function_result);
  auto [fake_function, fake_function_endpoint] = std::move(fake_function_result.value());

  fidl::WireResult alloc_res = function_client->AllocResources(1, {}, {});
  ASSERT_TRUE(alloc_res.ok()) << alloc_res.status_string();
  ASSERT_TRUE(alloc_res->is_ok()) << zx_status_get_string(alloc_res->error_value());
  uint8_t interface_num = alloc_res->value()->interface_nums[0];

  usb_interface_info_descriptor_t intf_desc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = interface_num,
      .b_alternate_setting = 0,
      .b_num_endpoints = 0,
      .b_interface_class = 8,
      .b_interface_sub_class = 6,
      .b_interface_protocol = 80,
      .i_interface = 0,
  };

  std::vector<uint8_t> descriptors(sizeof(intf_desc));
  memcpy(descriptors.data(), &intf_desc, sizeof(intf_desc));

  fidl::WireResult configure_res = function_client->Configure(
      fidl::VectorView<uint8_t>::FromExternal(descriptors.data(), descriptors.size()),
      std::move(fake_function_endpoint));
  ASSERT_TRUE(configure_res.ok()) << configure_res.FormatDescription();
  ASSERT_OK(configure_res.value());

  // Controller starts when all functions are registered.
  ExpectControllerStarted(true);

  // Set the stop completion before unbinding.
  libsync::Completion stop_completion;
  dut().RunInEnvironmentTypeContext(
      [&](UsbPeripheralTestEnvironment& env) { env.dci().set_stop_completion(&stop_completion); });

  // Close the fake function endpoint.
  fake_function->Unbind();

  // Wait for the controller to stop.
  ASSERT_OK(stop_completion.Wait(zx::sec(5)));

  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    env.dci().set_stop_completion(nullptr);
    EXPECT_FALSE(env.dci().controller_started());
  });
}

TEST_F(UsbPeripheralFunctionTest, AllocResources) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Endpoints<fendpoint::Endpoint> ep_endpoints1 =
      fidl::Endpoints<fendpoint::Endpoint>::Create();
  fidl::Endpoints<fendpoint::Endpoint> ep_endpoints2 =
      fidl::Endpoints<fendpoint::Endpoint>::Create();

  zx_info_handle_basic_t info1, info2;
  ASSERT_OK(ep_endpoints1.server.channel().get_info(ZX_INFO_HANDLE_BASIC, &info1, sizeof(info1),
                                                    nullptr, nullptr));
  ASSERT_OK(ep_endpoints2.server.channel().get_info(ZX_INFO_HANDLE_BASIC, &info2, sizeof(info2),
                                                    nullptr, nullptr));

  fidl::Arena arena;
  auto endpoints = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 2);
  endpoints[0].direction = fdescriptor::wire::EndpointDirection::kIn;
  endpoints[0].ep_info = BulkEpInfo(arena);
  endpoints[0].max_packet_size = 512;
  endpoints[0].endpoint = std::move(ep_endpoints1.server);
  endpoints[1].direction = fdescriptor::wire::EndpointDirection::kOut;
  endpoints[1].ep_info = BulkEpInfo(arena);
  endpoints[1].max_packet_size = 512;
  endpoints[1].endpoint = std::move(ep_endpoints2.server);

  auto strings = fidl::VectorView<fidl::StringView>(arena, 2);
  strings[0] = fidl::StringView(arena, "string1");
  strings[1] = fidl::StringView(arena, "string2");

  fidl::WireResult res = function_client->AllocResources(1, endpoints, strings);

  ASSERT_TRUE(res.ok()) << res.FormatDescription();
  ASSERT_TRUE(res->is_ok()) << zx_status_get_string(res->error_value());

  auto* response = res->value();
  ASSERT_EQ(response->interface_nums.size(), 1u);
  ASSERT_EQ(response->endpoint_addrs.size(), 2u);
  ASSERT_EQ(response->string_indices.size(), 2u);

  uint8_t ep1_addr = response->endpoint_addrs[0];
  uint8_t ep2_addr = response->endpoint_addrs[1];

  // Verify endpoints connected to DCI.
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    auto dci_ep1 = env.dci().TakeEndpoint(ep1_addr);
    auto dci_ep2 = env.dci().TakeEndpoint(ep2_addr);

    ASSERT_TRUE(dci_ep1.is_valid());
    ASSERT_TRUE(dci_ep2.is_valid());

    zx_info_handle_basic_t dci_info1, dci_info2;
    ASSERT_OK(dci_ep1.channel().get_info(ZX_INFO_HANDLE_BASIC, &dci_info1, sizeof(dci_info1),
                                         nullptr, nullptr));
    ASSERT_OK(dci_ep2.channel().get_info(ZX_INFO_HANDLE_BASIC, &dci_info2, sizeof(dci_info2),
                                         nullptr, nullptr));

    EXPECT_EQ(info1.koid, dci_info1.koid);
    EXPECT_EQ(info2.koid, dci_info2.koid);
  });

  zx::result fake_function_result = BindFakeFunction();
  ASSERT_OK(fake_function_result);
  auto [fake_function, fake_function_endpoint] = std::move(fake_function_result.value());

  struct {
    usb_interface_info_descriptor_t intf;
    usb_endpoint_info_descriptor_t ep1;
    usb_endpoint_info_descriptor_t ep2;
  } __PACKED combined_descriptors = {
      .intf = {
          .b_length = sizeof(usb_interface_info_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
          .b_interface_number = response->interface_nums[0],
          .b_num_endpoints = 2,
          .b_interface_class = 8,
          .b_interface_sub_class = 6,
          .b_interface_protocol = 80,
          .i_interface = response->string_indices[0],
      },
      .ep1 = {
          .b_length = sizeof(usb_endpoint_info_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
          .b_endpoint_address = ep1_addr,
          .bm_attributes = static_cast<uint8_t>(fdescriptor::EndpointType::kBulk),
          .w_max_packet_size = 512,
      },
      .ep2 = {
          .b_length = sizeof(usb_endpoint_info_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
          .b_endpoint_address = ep2_addr,
          .bm_attributes = static_cast<uint8_t>(fdescriptor::EndpointType::kBulk),
          .w_max_packet_size = 512,
      },
  };

  std::vector<uint8_t> descriptors_vec(sizeof(combined_descriptors));
  memcpy(descriptors_vec.data(), &combined_descriptors, sizeof(combined_descriptors));

  fidl::WireResult configure_res = function_client->Configure(
      fidl::VectorView<uint8_t>::FromExternal(descriptors_vec.data(), descriptors_vec.size()),
      std::move(fake_function_endpoint));

  ASSERT_TRUE(configure_res.ok()) << configure_res.status_string();
  ASSERT_TRUE(configure_res->is_ok());
}

TEST_F(UsbPeripheralFunctionTest, ResourceCleanupOnClose) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  auto function_client = std::move(function_client_result.value());

  fidl::Arena arena;
  auto endpoints = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
  endpoints[0].direction = fdescriptor::wire::EndpointDirection::kIn;
  endpoints[0].ep_info = BulkEpInfo(arena);
  endpoints[0].max_packet_size = 512;
  auto ep_endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
  endpoints[0].endpoint = std::move(ep_endpoints.server);

  auto strings = fidl::VectorView<fidl::StringView>(arena, 1);
  strings[0] = fidl::StringView(arena, "cleanup_test_string");

  fidl::WireResult res = function_client->AllocResources(1, endpoints, strings);
  ASSERT_TRUE(res.ok()) << res.FormatDescription();
  ASSERT_TRUE(res->is_ok()) << zx_status_get_string(res->error_value());

  // Verify resources are allocated.
  UsbPeripheral::ResourceAllocations allocations;
  dut().RunInDriverContext(
      [&](UsbPeripheral& peripheral) { allocations = peripheral.GetResourceAllocations(0); });
  ASSERT_EQ(allocations.interface_nums.size(), 1u);
  ASSERT_EQ(allocations.endpoint_addrs.size(), 1u);
  ASSERT_EQ(allocations.string_indices.size(), 1u);

  // Close the FIDL connection.
  function_client = {};

  // Verify resources are cleared.
  dut().runtime().RunUntil([&]() {
    dut().RunInDriverContext(
        [&](UsbPeripheral& peripheral) { allocations = peripheral.GetResourceAllocations(0); });
    return allocations.interface_nums.empty() && allocations.endpoint_addrs.empty() &&
           allocations.string_indices.empty();
  });
}

TEST_F(UsbPeripheralFunctionTest, AllocResourcesRollback) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  auto function_client = std::move(function_client_result.value());

  fidl::Arena arena;

  // 1. Initial success allocation to have a baseline of "used" resources.
  {
    auto endpoints = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
    endpoints[0].direction = fdescriptor::wire::EndpointDirection::kIn;
    endpoints[0].ep_info = BulkEpInfo(arena);
    endpoints[0].max_packet_size = 512;
    auto ep_endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
    endpoints[0].endpoint = std::move(ep_endpoints.server);

    auto strings = fidl::VectorView<fidl::StringView>(arena, 1);
    strings[0] = fidl::StringView(arena, "initial_string");

    fidl::WireResult res = function_client->AllocResources(1, endpoints, strings);
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res.value().is_ok()) << zx_status_get_string(res.value().error_value());
  }

  UsbPeripheral::ResourceAllocations initial;
  dut().RunInDriverContext(
      [&](UsbPeripheral& peripheral) { initial = peripheral.GetResourceAllocations(0); });
  ASSERT_EQ(initial.interface_nums.size(), 1u);
  ASSERT_EQ(initial.endpoint_addrs.size(), 1u);
  ASSERT_EQ(initial.string_indices.size(), 1u);

  // 2. Perform a request that should succeed for strings and endpoints, but
  //    fails for interfaces. We already have 1 interface. Requesting
  //    UsbPeripheral::MAX_INTERFACES more should fail.
  {
    auto endpoints = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
    endpoints[0].direction = fdescriptor::wire::EndpointDirection::kOut;
    endpoints[0].ep_info = BulkEpInfo(arena);
    endpoints[0].max_packet_size = 512;
    auto ep_endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
    endpoints[0].endpoint = std::move(ep_endpoints.server);

    auto strings = fidl::VectorView<fidl::StringView>(arena, 1);
    strings[0] = fidl::StringView(arena, "should_rollback");

    fidl::WireResult res =
        function_client->AllocResources(UsbPeripheral::kMaxInterfaces, endpoints, strings);
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    EXPECT_STATUS(res.value().error_value(), ZX_ERR_NO_RESOURCES);
  }

  // Verify only initial resources remain.
  UsbPeripheral::ResourceAllocations allocations;
  dut().RunInDriverContext(
      [&](UsbPeripheral& peripheral) { allocations = peripheral.GetResourceAllocations(0); });
  EXPECT_EQ(allocations.interface_nums, initial.interface_nums);
  EXPECT_EQ(allocations.endpoint_addrs, initial.endpoint_addrs);
  EXPECT_EQ(allocations.string_indices, initial.string_indices);

  // 3. Perform a request that should succeed for interfaces and endpoints, but
  //    fails for strings. Global strings (3) + Initial function strings taken.
  //    Requesting enough to exceed UsbPeripheral::MAX_STRINGS should fail.
  {
    auto endpoints = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
    endpoints[0].direction = fdescriptor::wire::EndpointDirection::kOut;
    endpoints[0].ep_info = BulkEpInfo(arena);
    endpoints[0].max_packet_size = 512;
    auto ep_endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
    endpoints[0].endpoint = std::move(ep_endpoints.server);

    std::vector<fidl::StringView> strings_vec(UsbPeripheral::kMaxStrings,
                                              fidl::StringView(arena, "too_many"));

    fidl::WireResult res = function_client->AllocResources(
        1, endpoints,
        fidl::VectorView<fidl::StringView>::FromExternal(strings_vec.data(), strings_vec.size()));
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    EXPECT_STATUS(res.value().error_value(), ZX_ERR_NO_RESOURCES);
  }

  // Verify only initial resources remain.
  dut().RunInDriverContext(
      [&](UsbPeripheral& peripheral) { allocations = peripheral.GetResourceAllocations(0); });
  EXPECT_EQ(allocations.interface_nums, initial.interface_nums);
  EXPECT_EQ(allocations.endpoint_addrs, initial.endpoint_addrs);
  EXPECT_EQ(allocations.string_indices, initial.string_indices);

  // 4. Perform a request that should succeed for strings and interfaces, but
  //    fails for endpoints. Initial function IN endpoint (1) taken. Total IN
  //    endpoints available: UsbPeripheral::IN_EP_END -
  //    UsbPeripheral::IN_EP_START + 1.
  {
    size_t total_in_eps = UsbPeripheral::kInEpEnd - UsbPeripheral::kInEpStart + 1;
    auto endpoints = fidl::VectorView<ffunction::wire::EndpointResource>(arena, total_in_eps);
    for (size_t i = 0; i < total_in_eps; i++) {
      endpoints[i].direction = fdescriptor::wire::EndpointDirection::kIn;
      endpoints[i].ep_info = BulkEpInfo(arena);
      endpoints[i].max_packet_size = 512;
      auto ep_endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
      endpoints[i].endpoint = std::move(ep_endpoints.server);
    }

    auto strings = fidl::VectorView<fidl::StringView>(arena, 1);
    strings[0] = fidl::StringView(arena, "should_rollback");

    fidl::WireResult res = function_client->AllocResources(1, endpoints, strings);
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    EXPECT_STATUS(res.value().error_value(), ZX_ERR_NO_RESOURCES);
  }

  // Verify only initial resources remain.
  dut().RunInDriverContext(
      [&](UsbPeripheral& peripheral) { allocations = peripheral.GetResourceAllocations(0); });
  EXPECT_EQ(allocations.interface_nums, initial.interface_nums);
  EXPECT_EQ(allocations.endpoint_addrs, initial.endpoint_addrs);
  EXPECT_EQ(allocations.string_indices, initial.string_indices);
}

TEST_F(UsbPeripheralFunctionTest, EndpointSetStall) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  zx::result<uint8_t> configure_result = ConfigureDefaultFunction(function_client, arena);
  ASSERT_OK(configure_result);
  uint8_t ep_addr = configure_result.value();

  // Test setting a stall on an allocated endpoint.
  auto res = function_client->EndpointSetStall(ep_addr);
  ASSERT_TRUE(res.ok()) << res.FormatDescription();
  ASSERT_OK(res.value());

  dut().RunInEnvironmentTypeContext([ep_addr](UsbPeripheralTestEnvironment& env) {
    auto stalls = env.dci().set_stalls();
    EXPECT_EQ(stalls.size(), 1u);
    EXPECT_EQ(stalls[0], ep_addr);
  });

  // Test double call to SetStall is forwarded and succeeds.
  auto res_double = function_client->EndpointSetStall(ep_addr);
  ASSERT_TRUE(res_double.ok()) << res_double.FormatDescription();
  ASSERT_OK(res_double.value());

  dut().RunInEnvironmentTypeContext([ep_addr](UsbPeripheralTestEnvironment& env) {
    auto stalls = env.dci().set_stalls();
    EXPECT_EQ(stalls.size(), 2u);
    EXPECT_EQ(stalls[1], ep_addr);
  });

  // Test an unknown/failing endpoint stall by toggling `fail_stall_` in our mock.
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().fail_stall_.store(true); });

  auto res2 = function_client->EndpointSetStall(ep_addr);
  ASSERT_TRUE(res2.ok()) << res2.FormatDescription();
  EXPECT_STATUS(res2.value(), ZX_ERR_IO_NOT_PRESENT);

  // Test setting a stall on an unallocated endpoint.
  uint8_t unallocated_ep_addr = (ep_addr == 0x81) ? 0x82 : 0x81;
  auto res3 = function_client->EndpointSetStall(unallocated_ep_addr);
  ASSERT_TRUE(res3.ok()) << res3.FormatDescription();
  EXPECT_STATUS(res3.value(), ZX_ERR_NOT_FOUND);
}

TEST_F(UsbPeripheralFunctionTest, EndpointClearStall) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  zx::result<uint8_t> configure_result = ConfigureDefaultFunction(function_client, arena);
  ASSERT_OK(configure_result);
  uint8_t ep_addr = configure_result.value();

  // Test clearing a stall on an allocated endpoint.
  auto res = function_client->EndpointClearStall(ep_addr);
  ASSERT_TRUE(res.ok()) << res.FormatDescription();
  ASSERT_OK(res.value());

  dut().RunInEnvironmentTypeContext([ep_addr](UsbPeripheralTestEnvironment& env) {
    auto stalls = env.dci().clear_stalls();
    EXPECT_EQ(stalls.size(), 1u);
    EXPECT_EQ(stalls[0], ep_addr);
  });

  // Test double call to ClearStall is forwarded and succeeds.
  auto res_double = function_client->EndpointClearStall(ep_addr);
  ASSERT_TRUE(res_double.ok()) << res_double.FormatDescription();
  ASSERT_OK(res_double.value());

  dut().RunInEnvironmentTypeContext([ep_addr](UsbPeripheralTestEnvironment& env) {
    auto stalls = env.dci().clear_stalls();
    EXPECT_EQ(stalls.size(), 2u);
    EXPECT_EQ(stalls[1], ep_addr);
  });

  // Test an unknown/failing endpoint stall by toggling `fail_stall_` in our mock.
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().fail_stall_.store(true); });

  auto res2 = function_client->EndpointClearStall(ep_addr);
  ASSERT_TRUE(res2.ok()) << res2.FormatDescription();
  EXPECT_STATUS(res2.value(), ZX_ERR_IO_NOT_PRESENT);

  // Test clearing a stall on an unallocated endpoint.
  uint8_t unallocated_ep_addr = (ep_addr == 0x81) ? 0x82 : 0x81;
  auto res3 = function_client->EndpointClearStall(unallocated_ep_addr);
  ASSERT_TRUE(res3.ok()) << res3.FormatDescription();
  EXPECT_STATUS(res3.value(), ZX_ERR_NOT_FOUND);
}

TEST_P(UsbPeripheralFunctionConfigureEndpointTest, ConfigureEndpoint) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  zx::result<uint8_t> configure_result = ConfigureDefaultFunction(function_client, arena);
  ASSERT_OK(configure_result);
  uint8_t ep_addr = configure_result.value();

  ffunction::wire::EndpointDescriptor desc = {
      .bm_attributes = 1,
      .w_max_packet_size = 2,
      .b_interval = 3,
  };

  auto config_builder = ffunction::wire::EndpointConfiguration::Builder(arena);
  config_builder.descriptor(desc);

  bool with_ss_companion = GetParam();
  ffunction::wire::SuperSpeedEndpointCompanionDescriptor ss_desc;
  if (with_ss_companion) {
    ss_desc = {
        .b_max_burst = 5,
        .bm_attributes = 4,
        .w_bytes_per_interval = 6,
    };
    config_builder.super_speed_companion(ss_desc);
  }

  ffunction::wire::EndpointConfiguration config = config_builder.Build();

  auto res = function_client->ConfigureEndpoint(ep_addr, config);
  ASSERT_TRUE(res.ok()) << res.FormatDescription();
  ASSERT_OK(res.value());

  dut().RunInEnvironmentTypeContext(
      [ep_addr, &desc, with_ss_companion, &ss_desc](UsbPeripheralTestEnvironment& env) {
        auto configured_eps = env.dci().configured_endpoints();
        auto configured_ss = env.dci().configured_endpoints_ss_companion();
        EXPECT_EQ(configured_eps.size(), 1u);
        EXPECT_EQ(configured_eps[0].b_endpoint_address, ep_addr);
        EXPECT_EQ(configured_eps[0].w_max_packet_size, desc.w_max_packet_size);
        EXPECT_EQ(configured_eps[0].bm_attributes, desc.bm_attributes);
        EXPECT_EQ(configured_eps[0].b_interval, desc.b_interval);
        if (with_ss_companion) {
          EXPECT_EQ(configured_ss[0].b_max_burst, ss_desc.b_max_burst);
          EXPECT_EQ(configured_ss[0].bm_attributes, ss_desc.bm_attributes);
          EXPECT_EQ(configured_ss[0].w_bytes_per_interval, ss_desc.w_bytes_per_interval);
        } else {
          EXPECT_EQ(configured_ss[0].b_max_burst, 0);
          EXPECT_EQ(configured_ss[0].bm_attributes, 0);
          EXPECT_EQ(configured_ss[0].w_bytes_per_interval, 0u);
        }
      });

  // Test unknown endpoint configuration.
  uint8_t unallocated_ep_addr = (ep_addr == 0x81) ? 0x82 : 0x81;
  auto res2 = function_client->ConfigureEndpoint(unallocated_ep_addr, config);
  ASSERT_TRUE(res2.ok()) << res2.FormatDescription();
  EXPECT_STATUS(res2.value(), ZX_ERR_NOT_FOUND);

  // Test failing configuration from DCI.
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().fail_configure_.store(true); });
  auto res3 = function_client->ConfigureEndpoint(ep_addr, config);
  ASSERT_TRUE(res3.ok()) << res3.FormatDescription();
  EXPECT_STATUS(res3.value(), ZX_ERR_IO_NOT_PRESENT);
}

INSTANTIATE_TEST_SUITE_P(UsbPeripheralFunctionConfigureEndpointTest,
                         UsbPeripheralFunctionConfigureEndpointTest, testing::Bool());

TEST_F(UsbPeripheralFunctionTest, DisableEndpoint) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  zx::result<uint8_t> configure_result = ConfigureDefaultFunction(function_client, arena);
  ASSERT_OK(configure_result);
  uint8_t ep_addr = configure_result.value();

  // Test disabling an allocated endpoint.
  auto res = function_client->DisableEndpoint(ep_addr);
  ASSERT_TRUE(res.ok()) << res.FormatDescription();
  ASSERT_TRUE(res->is_ok()) << zx_status_get_string(res->error_value());

  dut().RunInEnvironmentTypeContext([ep_addr](UsbPeripheralTestEnvironment& env) {
    auto disabled_eps = env.dci().disabled_endpoints();
    EXPECT_EQ(disabled_eps.size(), 1u);
    EXPECT_EQ(disabled_eps[0], ep_addr);
  });

  // Test double call to DisableEndpoint is forwarded and succeeds.
  auto res_double = function_client->DisableEndpoint(ep_addr);
  ASSERT_TRUE(res_double.ok()) << res_double.FormatDescription();
  ASSERT_TRUE(res_double->is_ok()) << zx_status_get_string(res_double->error_value());

  dut().RunInEnvironmentTypeContext([ep_addr](UsbPeripheralTestEnvironment& env) {
    auto disabled_eps = env.dci().disabled_endpoints();
    EXPECT_EQ(disabled_eps.size(), 2u);
    EXPECT_EQ(disabled_eps[1], ep_addr);
  });

  // Test unknown endpoint disable
  uint8_t unallocated_ep_addr = (ep_addr == 0x81) ? 0x82 : 0x81;
  auto res2 = function_client->DisableEndpoint(unallocated_ep_addr);
  ASSERT_TRUE(res2.ok()) << res2.FormatDescription();
  EXPECT_STATUS(res2.value(), ZX_ERR_NOT_FOUND);

  // Test failing disable from DCI when controller is unpowered/stopped.
  // ZX_ERR_IO_NOT_PRESENT is treated as success because the endpoint is already
  // effectively disabled in hardware when the DCI controller is disconnected or unpowered.
  auto fail_cleanup = fit::defer([&]() {
    dut().RunInEnvironmentTypeContext(
        [](UsbPeripheralTestEnvironment& env) { env.dci().fail_disable_status_.store(ZX_OK); });
  });
  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    env.dci().fail_disable_status_.store(ZX_ERR_IO_NOT_PRESENT);
  });
  auto res3 = function_client->DisableEndpoint(ep_addr);
  ASSERT_TRUE(res3.ok()) << res3.FormatDescription();
  EXPECT_OK(res3.value());

  // Test failing disable from DCI with an unexpected error status.
  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    env.dci().fail_disable_status_.store(ZX_ERR_INTERNAL);
  });
  auto res4 = function_client->DisableEndpoint(ep_addr);
  ASSERT_TRUE(res4.ok()) << res4.FormatDescription();
  EXPECT_STATUS(res4.value(), ZX_ERR_INTERNAL);
}

TEST_F(UsbPeripheralFunctionTest, DisableEndpointDuringClearFunctionsTeardownSucceeds) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  zx::result<uint8_t> ep_addr_result = ConfigureDefaultFunction(function_client, arena);
  ASSERT_OK(ep_addr_result);
  uint8_t ep_addr = ep_addr_result.value();

  fidl::WireSharedClient<ffunction::UsbFunction> shared_function_client(
      function_client.TakeClientEnd(),
      dut().runtime().StartBackgroundDispatcher()->async_dispatcher());

  libsync::Completion disable_completed;
  auto stop_cleanup = fit::defer([&]() {
    dut().RunInEnvironmentTypeContext(
        [](UsbPeripheralTestEnvironment& env) { env.dci().set_on_stop_controller(nullptr); });
  });
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().set_on_stop_controller([&]() {
      shared_function_client->DisableEndpoint(ep_addr).ThenExactlyOnce(
          [&](fidl::WireUnownedResult<ffunction::UsbFunction::DisableEndpoint>& res) {
            EXPECT_TRUE(res.ok()) << res.FormatDescription();
            if (res.ok()) {
              EXPECT_OK(res.value());
            }
            disable_completed.Signal();
          });
    });
  });

  auto peripheral_client = ConnectPeripheral();
  ASSERT_OK(peripheral_client);

  auto clear_res = peripheral_client.value()->ClearFunctions();
  ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();
  disable_completed.Wait();
  dut().runtime().RunUntilIdle();
}

TEST_F(UsbPeripheralFunctionTest, StateTransitionErrors) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  auto endpoints = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
  endpoints[0].direction = fdescriptor::wire::EndpointDirection::kIn;
  endpoints[0].ep_info = BulkEpInfo(arena);
  endpoints[0].max_packet_size = 512;
  auto ep_endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
  endpoints[0].endpoint = std::move(ep_endpoints.server);

  fidl::WireResult alloc_res =
      function_client->AllocResources(1, endpoints, fidl::VectorView<fidl::StringView>());
  ASSERT_TRUE(alloc_res.ok());
  ASSERT_OK(alloc_res.value());

  uint8_t ep_addr = alloc_res->value()->endpoint_addrs[0];

  // 1. Test endpoint methods before Configure -> should return ZX_ERR_BAD_STATE.
  {
    auto res = function_client->EndpointSetStall(ep_addr);
    ASSERT_TRUE(res.ok());
    EXPECT_STATUS(res.value(), ZX_ERR_BAD_STATE);
  }
  {
    auto res = function_client->EndpointClearStall(ep_addr);
    ASSERT_TRUE(res.ok());
    EXPECT_STATUS(res.value(), ZX_ERR_BAD_STATE);
  }
  {
    ffunction::wire::EndpointDescriptor desc = {
        .bm_attributes = 1,
        .w_max_packet_size = 2,
        .b_interval = 3,
    };
    auto config_builder = ffunction::wire::EndpointConfiguration::Builder(arena);
    config_builder.descriptor(desc);
    auto res = function_client->ConfigureEndpoint(ep_addr, config_builder.Build());
    ASSERT_TRUE(res.ok());
    EXPECT_STATUS(res.value(), ZX_ERR_BAD_STATE);
  }
  {
    auto res = function_client->DisableEndpoint(ep_addr);
    ASSERT_TRUE(res.ok());
    EXPECT_STATUS(res.value(), ZX_ERR_BAD_STATE);
  }

  // 2. Configure the function.
  zx::result fake_function_result = BindFakeFunction();
  ASSERT_OK(fake_function_result);
  auto [fake_function, fake_function_endpoint] = std::move(fake_function_result.value());

  usb_interface_info_descriptor_t intf_desc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = alloc_res->value()->interface_nums[0],
      .b_alternate_setting = 0,
      .b_num_endpoints = 1,
      .b_interface_class = 8,
      .b_interface_sub_class = 6,
      .b_interface_protocol = 80,
  };
  usb_endpoint_info_descriptor_t ep_desc = {
      .b_length = sizeof(usb_endpoint_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = ep_addr,
      .bm_attributes = static_cast<uint8_t>(fdescriptor::EndpointType::kBulk),
      .w_max_packet_size = 512,
  };
  std::vector<uint8_t> descriptors(sizeof(intf_desc) + sizeof(ep_desc));
  memcpy(descriptors.data(), &intf_desc, sizeof(intf_desc));
  memcpy(descriptors.data() + sizeof(intf_desc), &ep_desc, sizeof(ep_desc));

  fidl::WireResult configure_res = function_client->Configure(
      fidl::VectorView<uint8_t>::FromExternal(descriptors.data(), descriptors.size()),
      std::move(fake_function_endpoint));
  ASSERT_TRUE(configure_res.ok());
  ASSERT_OK(configure_res.value());

  // 3. Test AllocResources after Configure -> should return ZX_ERR_BAD_STATE.
  {
    auto endpoints2 = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 0);
    fidl::WireResult alloc_res2 =
        function_client->AllocResources(1, endpoints2, fidl::VectorView<fidl::StringView>());
    ASSERT_TRUE(alloc_res2.ok());
    EXPECT_STATUS(alloc_res2.value(), ZX_ERR_BAD_STATE);
  }
}

TEST_F(UsbPeripheralFunctionTest, ConfigureEndpointDuringSetConfigured) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  zx::result fake_function_result = BindFakeFunction();
  ASSERT_OK(fake_function_result);
  auto [fake_function, fake_function_endpoint] = std::move(fake_function_result.value());

  fidl::Arena arena;
  auto endpoints = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
  endpoints[0].direction = fdescriptor::wire::EndpointDirection::kIn;
  endpoints[0].ep_info = BulkEpInfo(arena);
  endpoints[0].max_packet_size = 512;
  auto ep_endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
  endpoints[0].endpoint = std::move(ep_endpoints.server);

  fidl::WireResult alloc_res =
      function_client->AllocResources(1, endpoints, fidl::VectorView<fidl::StringView>());
  ASSERT_TRUE(alloc_res.ok());
  ASSERT_OK(alloc_res.value());

  uint8_t ep_addr = alloc_res->value()->endpoint_addrs[0];
  uint8_t interface_num = alloc_res->value()->interface_nums[0];

  std::vector<uint8_t> descriptors;
  usb_interface_info_descriptor_t intf_desc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = interface_num,
      .b_alternate_setting = 0,
      .b_num_endpoints = 0,
  };
  descriptors.resize(sizeof(intf_desc));
  memcpy(descriptors.data(), &intf_desc, sizeof(intf_desc));

  fidl::WireResult configure_res = function_client->Configure(
      fidl::VectorView<uint8_t>::FromExternal(descriptors.data(), descriptors.size()),
      std::move(fake_function_endpoint));
  ASSERT_TRUE(configure_res.ok()) << configure_res.FormatDescription();
  ASSERT_OK(configure_res.value());

  ExpectControllerStarted(true);
  ASSERT_OK(dci()->SetConnected(true).status());

  libsync::Completion configure_endpoint_completed;

  // Set the callback that simulates the condition of calling back into the
  // function before responding to set configured.
  auto callback_cleanup = fit::defer([&]() { fake_function->set_on_set_configured(nullptr); });
  fake_function->set_on_set_configured([&]() {
    fidl::Arena arena;
    ffunction::wire::EndpointDescriptor desc;
    desc.bm_attributes = 2;
    desc.w_max_packet_size = 512;
    desc.b_interval = 0;
    auto config_builder = ffunction::wire::EndpointConfiguration::Builder(arena);
    config_builder.descriptor(desc);

    auto res = function_client->ConfigureEndpoint(ep_addr, config_builder.Build());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_OK(res.value());

    configure_endpoint_completed.Signal();
  });

  // Trigger SetConfigured by sending standard endpoint request SetConfiguration = 1
  fdescriptor::wire::UsbSetup setup;
  setup.bm_request_type = fdescriptor::EndpointDirection::kOut |
                          fdescriptor::RequestRecipient::kDevice |
                          fdescriptor::RequestType::kStandard;
  setup.b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration);
  setup.w_value = 1;
  setup.w_index = 0;
  setup.w_length = 0;

  std::vector<uint8_t> unused;
  fidl::WireUnownedResult config_res =
      dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));
  ASSERT_TRUE(config_res.ok()) << config_res.FormatDescription();
  ASSERT_OK(config_res.value());

  fake_function->WaitUntilCalled();
  EXPECT_TRUE(fake_function->set_configured_called());
  EXPECT_TRUE(fake_function->configured());

  ASSERT_OK(configure_endpoint_completed.Wait(zx::sec(5)));

  dut().RunInEnvironmentTypeContext([ep_addr](UsbPeripheralTestEnvironment& env) {
    auto configured_eps = env.dci().configured_endpoints();
    EXPECT_EQ(configured_eps.size(), 1u);
    EXPECT_EQ(configured_eps[0].b_endpoint_address, ep_addr);
  });
}

// ============================================================================
// NEW CONTRACT TESTS (Missing Matrix Items)
// ============================================================================

// [FUNC-1.4] ConnectToEndpoint validates ep not bound (fails ALREADY_BOUND)
TEST_F(UsbPeripheralFunctionTest, ConnectToEndpointFailsIfAlreadyBound) {
  ExpectControllerStarted(false);

  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  zx::result<uint8_t> ep_addr_result = ConfigureDefaultFunction(function_client, arena);
  ASSERT_OK(ep_addr_result);
  uint8_t ep_addr = ep_addr_result.value();

  // First connection.
  auto ep_endpoints1 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  fidl::WireResult connect_res1 =
      function_client->ConnectToEndpoint(ep_addr, std::move(ep_endpoints1.server));
  ASSERT_TRUE(connect_res1.ok()) << connect_res1.FormatDescription();
  ASSERT_OK(connect_res1.value());

  // Second connection to same endpoint should fail.
  // Tell fake DCI to return ALREADY_BOUND for next connections.
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().fail_already_bound_.store(true); });

  auto ep_endpoints2 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  fidl::WireResult connect_res2 =
      function_client->ConnectToEndpoint(ep_addr, std::move(ep_endpoints2.server));
  ASSERT_TRUE(connect_res2.ok()) << connect_res2.FormatDescription();
  EXPECT_STATUS(connect_res2.value(), ZX_ERR_ALREADY_BOUND);
}

// [FUNC-2.2] Configure validates first descriptor is Interface/IAD (fails INVALID_ARGS)
TEST_F(UsbPeripheralFunctionTest, ConfigureFailsIfFirstDescriptorNotInterfaceOrIad) {
  ExpectControllerStarted(false);

  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  zx::result fake_function_result = BindFakeFunction();
  ASSERT_OK(fake_function_result);
  auto [fake_function, fake_function_endpoint] = std::move(fake_function_result.value());

  fidl::WireResult alloc_res = function_client->AllocResources(1, {}, {});
  ASSERT_TRUE(alloc_res.ok()) << alloc_res.status_string();
  ASSERT_TRUE(alloc_res->is_ok());

  // Pass endpoint descriptor first instead of Interface.
  usb_endpoint_info_descriptor_t ep_desc = {
      .b_length = sizeof(usb_endpoint_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = 0x81,
      .bm_attributes = static_cast<uint8_t>(fdescriptor::EndpointType::kBulk),
      .w_max_packet_size = 512,
  };
  std::vector<uint8_t> descriptors(sizeof(ep_desc));
  memcpy(descriptors.data(), &ep_desc, sizeof(ep_desc));

  fidl::WireResult configure_res = function_client->Configure(
      fidl::VectorView<uint8_t>::FromExternal(descriptors.data(), descriptors.size()),
      std::move(fake_function_endpoint));
  ASSERT_TRUE(configure_res.ok()) << configure_res.FormatDescription();
  EXPECT_STATUS(configure_res.value(), ZX_ERR_INVALID_ARGS);
}

class UsbPeripheralAllocationTest : public UsbPeripheralHarness<false> {
 public:
  usb_peripheral_config::Config GetDriverConfig() override {
    usb_peripheral_config::Config config;
    config.functions() = {"test"};
    return config;
  }
};

TEST_F(UsbPeripheralAllocationTest, BestFit) {
  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    std::vector<FakeDevice::EndpointCaps> caps = {
        {0x81, 64, {FakeDevice::EpType::kBulk, FakeDevice::EpType::kInterrupt}},
        {0x82, 512, {FakeDevice::EpType::kBulk, FakeDevice::EpType::kInterrupt}},
        {0x01, 512, {FakeDevice::EpType::kBulk, FakeDevice::EpType::kInterrupt}},
    };
    env.dci().SetHardwareInfo(std::move(caps), false);
  });

  StartDriverWithConfig(GetDriverConfig());

  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  auto function_client = std::move(function_client_result.value());

  fidl::Arena arena;
  auto endpoints = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 3);

  auto ep_endpoints1 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  endpoints[0].direction = fdescriptor::wire::EndpointDirection::kIn;
  endpoints[0].ep_info = InterruptEpInfo(arena);
  endpoints[0].max_packet_size = 16;
  endpoints[0].endpoint = std::move(ep_endpoints1.server);

  auto ep_endpoints2 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  endpoints[1].direction = fdescriptor::wire::EndpointDirection::kIn;
  endpoints[1].ep_info = BulkEpInfo(arena);
  endpoints[1].max_packet_size = 512;
  endpoints[1].endpoint = std::move(ep_endpoints2.server);

  auto ep_endpoints3 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  endpoints[2].direction = fdescriptor::wire::EndpointDirection::kOut;
  endpoints[2].ep_info = BulkEpInfo(arena);
  endpoints[2].max_packet_size = 512;
  endpoints[2].endpoint = std::move(ep_endpoints3.server);

  fidl::WireResult res = function_client->AllocResources(1, endpoints, {});
  ASSERT_TRUE(res.ok()) << res.FormatDescription();
  ASSERT_TRUE(res->is_ok()) << zx_status_get_string(res->error_value());

  auto* response = res->value();
  ASSERT_EQ(response->endpoint_addrs.size(), 3u);
  EXPECT_EQ(response->endpoint_addrs[0], 0x81);
  EXPECT_EQ(response->endpoint_addrs[1], 0x82);
  EXPECT_EQ(response->endpoint_addrs[2], 0x01);
  // Verify inspect
  this->dut().RunInDriverContext([](UsbPeripheral& peripheral) {
    auto hierarchy = usb_inspect::ReadHierarchyFromInspector(peripheral.inspector());
    auto* node = hierarchy.GetByPath({"usb-peripheral", "hardware_info"});
    ASSERT_NE(node, nullptr);
    EXPECT_THAT(*node,
                NodeMatches(PropertyList(Contains(BoolIs("supports_dynamic_ep_sizing", false)))));

    auto* ep_81 = hierarchy.GetByPath({"usb-peripheral", "hardware_info", "ep_0x81"});
    ASSERT_NE(ep_81, nullptr);
    EXPECT_THAT(*ep_81, NodeMatches(PropertyList(Contains(UintIs("max_packet_size_limit", 64)))));
    EXPECT_THAT(
        *ep_81,
        NodeMatches(PropertyList(Contains(StringIs("supported_types", "bulk, interrupt")))));

    auto* ep_82 = hierarchy.GetByPath({"usb-peripheral", "hardware_info", "ep_0x82"});
    ASSERT_NE(ep_82, nullptr);
    EXPECT_THAT(*ep_82, NodeMatches(PropertyList(Contains(UintIs("max_packet_size_limit", 512)))));
    EXPECT_THAT(
        *ep_82,
        NodeMatches(PropertyList(Contains(StringIs("supported_types", "bulk, interrupt")))));

    auto* ep_01 = hierarchy.GetByPath({"usb-peripheral", "hardware_info", "ep_0x01"});
    ASSERT_NE(ep_01, nullptr);
    EXPECT_THAT(*ep_01, NodeMatches(PropertyList(Contains(UintIs("max_packet_size_limit", 512)))));
    EXPECT_THAT(
        *ep_01,
        NodeMatches(PropertyList(Contains(StringIs("supported_types", "bulk, interrupt")))));
  });
}

TEST_F(UsbPeripheralAllocationTest, Dynamic) {
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().SetHardwareInfo({}, true); });

  StartDriverWithConfig(GetDriverConfig());

  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  auto function_client = std::move(function_client_result.value());

  fidl::Arena arena;
  auto endpoints = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 2);

  auto ep_endpoints1 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  endpoints[0].direction = fdescriptor::wire::EndpointDirection::kIn;
  endpoints[0].ep_info = BulkEpInfo(arena);
  endpoints[0].max_packet_size = 512;
  endpoints[0].endpoint = std::move(ep_endpoints1.server);

  auto ep_endpoints2 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  endpoints[1].direction = fdescriptor::wire::EndpointDirection::kOut;
  endpoints[1].ep_info = BulkEpInfo(arena);
  endpoints[1].max_packet_size = 512;
  endpoints[1].endpoint = std::move(ep_endpoints2.server);

  fidl::WireResult res = function_client->AllocResources(1, endpoints, {});
  ASSERT_TRUE(res.ok()) << res.FormatDescription();
  ASSERT_TRUE(res->is_ok()) << zx_status_get_string(res->error_value());

  auto* response = res->value();
  ASSERT_EQ(response->endpoint_addrs.size(), 2u);
  EXPECT_EQ(response->endpoint_addrs[0], 0x81);
  EXPECT_EQ(response->endpoint_addrs[1], 0x01);

  bool alloc_called = false;
  dut().RunInEnvironmentTypeContext(
      [&](UsbPeripheralTestEnvironment& env) { alloc_called = env.dci().alloc_called(); });
  EXPECT_TRUE(alloc_called);
}

TEST_F(UsbPeripheralAllocationTest, AllocationRollback) {
  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    env.dci().SetHardwareInfo({}, true);
    // Limit allocations to 1. The second one will fail.
    env.dci().set_max_allocs(1);
    env.dci().clear_freed_endpoints();
  });

  StartDriverWithConfig(GetDriverConfig());

  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  auto function_client = std::move(function_client_result.value());

  fidl::Arena arena;
  auto endpoints = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 2);

  auto ep_endpoints1 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  endpoints[0].direction = fdescriptor::wire::EndpointDirection::kIn;
  endpoints[0].ep_info = BulkEpInfo(arena);
  endpoints[0].max_packet_size = 512;
  endpoints[0].endpoint = std::move(ep_endpoints1.server);

  auto ep_endpoints2 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  endpoints[1].direction = fdescriptor::wire::EndpointDirection::kOut;
  endpoints[1].ep_info = BulkEpInfo(arena);
  endpoints[1].max_packet_size = 512;
  endpoints[1].endpoint = std::move(ep_endpoints2.server);

  // This should fail because we only allow 1 allocation, but we requested 2.
  fidl::WireResult res = function_client->AllocResources(1, endpoints, {});
  ASSERT_TRUE(res.ok()) << res.FormatDescription();
  ASSERT_TRUE(res->is_error());
  EXPECT_EQ(res->error_value(), ZX_ERR_NO_RESOURCES);

  // Verify that the first endpoint (0x81) was freed.
  std::vector<uint8_t> freed_endpoints;
  dut().RunInEnvironmentTypeContext(
      [&](UsbPeripheralTestEnvironment& env) { freed_endpoints = env.dci().freed_endpoints(); });
  ASSERT_EQ(freed_endpoints.size(), 1u);
  EXPECT_EQ(freed_endpoints[0], 0x81);
}

// Stall EP0 if Control returns error
TEST_F(UsbPeripheralFunctionTest, ControlStallsEp0OnError) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  zx::result fake_function_result = BindFakeFunction();
  ASSERT_OK(fake_function_result);
  auto [fake_function, fake_function_endpoint] = std::move(fake_function_result.value());

  fidl::WireResult alloc_res = function_client->AllocResources(1, {}, {});
  ASSERT_TRUE(alloc_res.ok()) << alloc_res.status_string();
  ASSERT_TRUE(alloc_res->is_ok());
  uint8_t interface_num = alloc_res->value()->interface_nums[0];

  usb_interface_info_descriptor_t intf_desc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = interface_num,
      .b_alternate_setting = 0,
      .b_num_endpoints = 0,
      .b_interface_class = 8,
      .b_interface_sub_class = 6,
      .b_interface_protocol = 80,
  };
  std::vector<uint8_t> descriptors(sizeof(intf_desc));
  memcpy(descriptors.data(), &intf_desc, sizeof(intf_desc));

  fidl::WireResult configure_res = function_client->Configure(
      fidl::VectorView<uint8_t>::FromExternal(descriptors.data(), descriptors.size()),
      std::move(fake_function_endpoint));
  ASSERT_TRUE(configure_res.ok());
  ASSERT_OK(configure_res.value());

  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  fidl::Arena arena;
  std::vector<uint8_t> unused;

  // Configure first.
  fdescriptor::wire::UsbSetup setup;
  setup.bm_request_type = fdescriptor::EndpointDirection::kOut |
                          fdescriptor::RequestRecipient::kDevice |
                          fdescriptor::RequestType::kStandard;
  setup.b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration);
  setup.w_value = 1;  // Configuration 1
  setup.w_index = 0;
  setup.w_length = 0;

  fidl::WireUnownedResult config_res =
      dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));
  EXPECT_TRUE(config_res.ok()) << config_res.FormatDescription();
  ASSERT_OK(config_res.value());
  fake_function->WaitUntilCalled();

  // Set control status to return error.
  fake_function->set_control_status(ZX_ERR_NOT_SUPPORTED);

  // Test Control via provided endpoint request (vendor request, directed to interface).
  setup.bm_request_type = fdescriptor::EndpointDirection::kIn |
                          fdescriptor::RequestRecipient::kInterface |
                          fdescriptor::RequestType::kVendor;
  setup.b_request = 0xAA;
  setup.w_value = 0x01;
  setup.w_index = interface_num;  // Use interface_num to route to this function.
  setup.w_length = 3;

  fidl::WireUnownedResult control_res =
      dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));

  // The control call should return error status.
  ASSERT_TRUE(control_res.ok()) << control_res.FormatDescription();
  ASSERT_TRUE(control_res->is_error());
  EXPECT_STATUS(control_res->error_value(), ZX_ERR_NOT_SUPPORTED);
}

// [INTF-2.2] Stall EP0 if SetConfigured returns error
TEST_F(UsbPeripheralFunctionTest, SetConfiguredStallsEp0OnError) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  zx::result fake_function_result = BindFakeFunction();
  ASSERT_OK(fake_function_result);
  auto [fake_function, fake_function_endpoint] = std::move(fake_function_result.value());

  fidl::WireResult alloc_res = function_client->AllocResources(1, {}, {});
  ASSERT_TRUE(alloc_res.ok()) << alloc_res.status_string();
  ASSERT_TRUE(alloc_res->is_ok());
  uint8_t interface_num = alloc_res->value()->interface_nums[0];

  usb_interface_info_descriptor_t intf_desc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = interface_num,
      .b_alternate_setting = 0,
      .b_num_endpoints = 0,
      .b_interface_class = 8,
      .b_interface_sub_class = 6,
      .b_interface_protocol = 80,
  };
  std::vector<uint8_t> descriptors(sizeof(intf_desc));
  memcpy(descriptors.data(), &intf_desc, sizeof(intf_desc));

  fidl::WireResult configure_res = function_client->Configure(
      fidl::VectorView<uint8_t>::FromExternal(descriptors.data(), descriptors.size()),
      std::move(fake_function_endpoint));
  ASSERT_TRUE(configure_res.ok());
  ASSERT_OK(configure_res.value());

  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  // Set SetConfigured status to return error.
  fake_function->set_set_configured_status(ZX_ERR_BAD_STATE);

  fidl::Arena arena;
  std::vector<uint8_t> unused;
  fdescriptor::wire::UsbSetup setup;
  setup.bm_request_type = fdescriptor::EndpointDirection::kOut |
                          fdescriptor::RequestRecipient::kDevice |
                          fdescriptor::RequestType::kStandard;
  setup.b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration);
  setup.w_value = 1;
  setup.w_index = 0;
  setup.w_length = 0;

  fidl::WireUnownedResult control_res =
      dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));

  // The control call should return error status.
  ASSERT_TRUE(control_res.ok()) << control_res.FormatDescription();
  ASSERT_TRUE(control_res->is_error());
  EXPECT_STATUS(control_res->error_value(), ZX_ERR_BAD_STATE);
}

// [INTF-3.2] Stall EP0 if SetInterface returns error
TEST_F(UsbPeripheralFunctionTest, SetInterfaceStallsEp0OnError) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  zx::result fake_function_result = BindFakeFunction();
  ASSERT_OK(fake_function_result);
  auto [fake_function, fake_function_endpoint] = std::move(fake_function_result.value());

  fidl::WireResult alloc_res = function_client->AllocResources(1, {}, {});
  ASSERT_TRUE(alloc_res.ok()) << alloc_res.status_string();
  ASSERT_TRUE(alloc_res->is_ok());
  uint8_t interface_num = alloc_res->value()->interface_nums[0];

  usb_interface_info_descriptor_t intf_desc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = interface_num,
      .b_alternate_setting = 0,
      .b_num_endpoints = 0,
      .b_interface_class = 8,
      .b_interface_sub_class = 6,
      .b_interface_protocol = 80,
  };
  std::vector<uint8_t> descriptors(sizeof(intf_desc));
  memcpy(descriptors.data(), &intf_desc, sizeof(intf_desc));

  fidl::WireResult configure_res = function_client->Configure(
      fidl::VectorView<uint8_t>::FromExternal(descriptors.data(), descriptors.size()),
      std::move(fake_function_endpoint));
  ASSERT_TRUE(configure_res.ok());
  ASSERT_OK(configure_res.value());

  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  fidl::Arena arena;
  std::vector<uint8_t> unused;

  // Configure first.
  fdescriptor::wire::UsbSetup setup;
  setup.bm_request_type = fdescriptor::EndpointDirection::kOut |
                          fdescriptor::RequestRecipient::kDevice |
                          fdescriptor::RequestType::kStandard;
  setup.b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration);
  setup.w_value = 1;  // Configuration 1
  setup.w_index = 0;
  setup.w_length = 0;

  fidl::WireUnownedResult config_res =
      dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));
  EXPECT_TRUE(config_res.ok()) << config_res.FormatDescription();
  ASSERT_OK(config_res.value());
  fake_function->WaitUntilCalled();

  // Set SetInterface status to return error.
  fake_function->set_set_interface_status(ZX_ERR_NOT_SUPPORTED);

  setup.bm_request_type = fdescriptor::EndpointDirection::kOut |
                          fdescriptor::RequestRecipient::kInterface |
                          fdescriptor::RequestType::kStandard;
  setup.b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface);
  setup.w_value = 1;  // Alt setting 1
  setup.w_index = interface_num;
  setup.w_length = 0;

  fidl::WireUnownedResult control_res =
      dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));

  // The control call should return error status.
  ASSERT_TRUE(control_res.ok()) << control_res.FormatDescription();
  ASSERT_TRUE(control_res->is_error());
  EXPECT_STATUS(control_res->error_value(), ZX_ERR_NOT_SUPPORTED);
}

TEST_F(UsbPeripheralFunctionTest, SetFeatureEndpointHaltStallsWithoutCanceling) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  zx::result<uint8_t> ep_addr_result = ConfigureDefaultFunction(function_client, arena);
  ASSERT_OK(ep_addr_result);
  uint8_t ep_addr = ep_addr_result.value();

  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  // Configure first to make the peripheral active.
  fdescriptor::wire::UsbSetup config_setup;
  config_setup.bm_request_type = fdescriptor::EndpointDirection::kOut |
                                 fdescriptor::RequestRecipient::kDevice |
                                 fdescriptor::RequestType::kStandard;
  config_setup.b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration);
  config_setup.w_value = 1;  // Configuration 1
  config_setup.w_index = 0;
  config_setup.w_length = 0;

  std::vector<uint8_t> unused;
  fidl::WireUnownedResult config_res =
      dci().buffer(arena)->Control(config_setup, fidl::VectorView<uint8_t>::FromExternal(unused));
  EXPECT_TRUE(config_res.ok()) << config_res.FormatDescription();
  ASSERT_OK(config_res.value());

  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    env.dci().clear_cancelled_endpoints();
    env.dci().clear_set_stalls();
  });

  fdescriptor::wire::UsbSetup halt_setup;
  halt_setup.bm_request_type = fdescriptor::EndpointDirection::kOut |
                               fdescriptor::RequestRecipient::kEndpoint |
                               fdescriptor::RequestType::kStandard;
  halt_setup.b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetFeature);
  halt_setup.w_value = fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt);
  halt_setup.w_index = ep_addr;
  halt_setup.w_length = 0;

  auto res1 =
      dci().buffer(arena)->Control(halt_setup, fidl::VectorView<uint8_t>::FromExternal(unused));
  ASSERT_TRUE(res1.ok()) << res1.FormatDescription();
  ASSERT_OK(res1.value());

  // SET_FEATURE(ENDPOINT_HALT) must invoke EndpointSetStall without calling UsbDci.CancelAll.
  dut().RunInEnvironmentTypeContext([ep_addr](UsbPeripheralTestEnvironment& env) {
    EXPECT_TRUE(env.dci().cancelled_endpoints().empty());
    ASSERT_EQ(env.dci().set_stalls().size(), 1u);
    EXPECT_EQ(env.dci().set_stalls()[0], ep_addr);
  });

  // SET_FEATURE(ENDPOINT_HALT) on an unallocated endpoint address rejects with ZX_ERR_NOT_FOUND
  // without invoking CancelAll or EndpointSetStall.
  uint8_t unallocated_ep_addr = (ep_addr == 0x81) ? 0x82 : 0x81;
  fdescriptor::wire::UsbSetup invalid_halt_setup = halt_setup;
  invalid_halt_setup.w_index = unallocated_ep_addr;

  auto res2 = dci().buffer(arena)->Control(invalid_halt_setup,
                                           fidl::VectorView<uint8_t>::FromExternal(unused));
  ASSERT_TRUE(res2.ok()) << res2.FormatDescription();
  ASSERT_TRUE(res2->is_error());
  EXPECT_STATUS(res2->error_value(), ZX_ERR_NOT_FOUND);

  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    EXPECT_TRUE(env.dci().cancelled_endpoints().empty());
    EXPECT_EQ(env.dci().set_stalls().size(), 1u);
  });
}

// Verify that SetConfiguration(1) (initial and repeat) and SetConfiguration(0) do not issue
// redundant DCI EndpointClearStall calls when the function driver disables and re-configures its
// endpoints during SetConfigured(), while still clearing GET_STATUS(ENDPOINT) halt tracking.
TEST_F(UsbPeripheralFunctionTest, SetConfigurationSkipsClearStallForReconfiguredEndpoints) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  zx::result fake_function_result = BindFakeFunction();
  ASSERT_OK(fake_function_result);
  auto [fake_function, fake_function_endpoint] = std::move(fake_function_result.value());

  fidl::Arena arena;
  auto endpoints = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
  endpoints[0].direction = fdescriptor::wire::EndpointDirection::kOut;
  endpoints[0].ep_info = BulkEpInfo(arena);
  endpoints[0].max_packet_size = 512;
  auto ep_endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
  endpoints[0].endpoint = std::move(ep_endpoints.server);

  fidl::WireResult alloc_res =
      function_client->AllocResources(1, endpoints, fidl::VectorView<fidl::StringView>());
  ASSERT_TRUE(alloc_res.ok());
  ASSERT_OK(alloc_res.value());
  uint8_t ep_addr = alloc_res->value()->endpoint_addrs[0];
  uint8_t interface_num = alloc_res->value()->interface_nums[0];

  struct {
    usb_interface_info_descriptor_t intf;
    usb_endpoint_info_descriptor_t ep;
  } __PACKED desc = {
      .intf = {
          .b_length = sizeof(usb_interface_info_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
          .b_interface_number = interface_num,
          .b_alternate_setting = 0,
          .b_num_endpoints = 1,
      },
      .ep = {
          .b_length = sizeof(usb_endpoint_info_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
          .b_endpoint_address = ep_addr,
          .bm_attributes = 2,
          .w_max_packet_size = htole16(512),
          .b_interval = 0,
      },
  };

  fidl::WireResult configure_res = function_client->Configure(
      fidl::VectorView<uint8_t>::FromExternal(reinterpret_cast<uint8_t*>(&desc), sizeof(desc)),
      std::move(fake_function_endpoint));
  ASSERT_TRUE(configure_res.ok()) << configure_res.FormatDescription();
  ASSERT_OK(configure_res.value());

  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  auto configure_ep = [&]() {
    fidl::Arena ep_arena;
    ffunction::wire::EndpointDescriptor ep_desc = {
        .bm_attributes = 2,
        .w_max_packet_size = 512,
        .b_interval = 0,
    };
    auto cfg =
        ffunction::wire::EndpointConfiguration::Builder(ep_arena).descriptor(ep_desc).Build();
    auto res = function_client->ConfigureEndpoint(ep_addr, cfg);
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    EXPECT_OK(res.value());
  };
  auto disable_ep = [&]() {
    auto res = function_client->DisableEndpoint(ep_addr);
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    EXPECT_OK(res.value());
  };

  auto callback_cleanup = fit::defer([&]() {
    fake_function->set_on_set_configured(nullptr);
    fake_function->set_on_set_interface(nullptr);
  });
  fake_function->set_on_set_configured([&]() {
    if (fake_function->configured()) {
      configure_ep();
    } else {
      disable_ep();
    }
  });

  auto send_setup = [&](fdescriptor::wire::UsbSetup setup) {
    std::vector<uint8_t> unused;
    return dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));
  };
  auto set_config = [&](uint16_t value) {
    fdescriptor::wire::UsbSetup setup = {
        .bm_request_type = fdescriptor::EndpointDirection::kOut |
                           fdescriptor::RequestRecipient::kDevice |
                           fdescriptor::RequestType::kStandard,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
        .w_value = value,
        .w_index = 0,
        .w_length = 0,
    };
    auto res = send_setup(setup);
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_OK(res.value());
  };

  // 1. Initial SET_CONFIGURATION(1): ConfigureEndpoint initializes the endpoint; no ClearStall.
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().clear_clear_stalls(); });
  ASSERT_NO_FATAL_FAILURE(set_config(1));
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { EXPECT_TRUE(env.dci().clear_stalls().empty()); });

  // 2. Stall via UsbFunction::EndpointSetStall and verify GET_STATUS reflects it.
  {
    auto stall_res = function_client->EndpointSetStall(ep_addr);
    ASSERT_TRUE(stall_res.ok()) << stall_res.FormatDescription();
    ASSERT_OK(stall_res.value());
  }
  ExpectEndpointHalted(ep_addr, true, "after EndpointSetStall");

  // 3. Repeat SET_CONFIGURATION(1): DisableEndpoint + ConfigureEndpoint resets hardware state;
  //    no ClearStall is issued, and GET_STATUS returns 0.
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().clear_clear_stalls(); });
  ASSERT_NO_FATAL_FAILURE(set_config(1));
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { EXPECT_TRUE(env.dci().clear_stalls().empty()); });
  ExpectEndpointHalted(ep_addr, false, "after repeat SetConfiguration(1)");

  // 3b. Repeat SET_CONFIGURATION(1) where the function leaves an already-enabled endpoint
  //     untouched (no DisableEndpoint/ConfigureEndpoint): fallback ClearStall runs once.
  fake_function->set_on_set_configured(nullptr);
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().clear_clear_stalls(); });
  ASSERT_NO_FATAL_FAILURE(set_config(1));
  dut().RunInEnvironmentTypeContext([ep_addr](UsbPeripheralTestEnvironment& env) {
    ASSERT_EQ(env.dci().clear_stalls().size(), 1u);
    EXPECT_EQ(env.dci().clear_stalls()[0], ep_addr);
  });
  fake_function->set_on_set_configured([&]() {
    if (fake_function->configured()) {
      configure_ep();
    } else {
      disable_ep();
    }
  });

  // 4. SET_INTERFACE(0, 0) where function re-initializes (DisableEndpoint + ConfigureEndpoint):
  //    no ClearStall is issued.
  fake_function->set_on_set_interface([&](uint8_t, uint8_t) {
    disable_ep();
    configure_ep();
  });
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().clear_clear_stalls(); });
  fdescriptor::wire::UsbSetup set_intf_setup = {
      .bm_request_type = fdescriptor::EndpointDirection::kOut |
                         fdescriptor::RequestRecipient::kInterface |
                         fdescriptor::RequestType::kStandard,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface),
      .w_value = 0,
      .w_index = interface_num,
      .w_length = 0,
  };
  {
    auto res = send_setup(set_intf_setup);
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_OK(res.value());
  }
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { EXPECT_TRUE(env.dci().clear_stalls().empty()); });

  // 5. SET_INTERFACE(0, 0) where function calls EndpointClearStall itself: no redundant second
  //    DCI EndpointClearStall is issued.
  fake_function->set_on_set_interface([&](uint8_t, uint8_t) {
    auto res = function_client->EndpointClearStall(ep_addr);
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    EXPECT_OK(res.value());
  });
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().clear_clear_stalls(); });
  {
    auto res = send_setup(set_intf_setup);
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_OK(res.value());
  }
  dut().RunInEnvironmentTypeContext([ep_addr](UsbPeripheralTestEnvironment& env) {
    ASSERT_EQ(env.dci().clear_stalls().size(), 1u);
    EXPECT_EQ(env.dci().clear_stalls()[0], ep_addr);
  });

  // 6. SET_INTERFACE(0, 0) where function is a no-op (or calls ConfigureEndpoint on an already-
  //    enabled endpoint without DisableEndpoint): peripheral issues DCI EndpointClearStall to
  //    guarantee data-toggle reset.
  fake_function->set_on_set_interface([&](uint8_t, uint8_t) { configure_ep(); });
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().clear_clear_stalls(); });
  {
    auto res = send_setup(set_intf_setup);
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_OK(res.value());
  }
  dut().RunInEnvironmentTypeContext([ep_addr](UsbPeripheralTestEnvironment& env) {
    ASSERT_EQ(env.dci().clear_stalls().size(), 1u);
    EXPECT_EQ(env.dci().clear_stalls()[0], ep_addr);
  });

  // 7. SET_INTERFACE returning an error leaves stalled_eps_ intact and does not call ClearStall.
  {
    auto stall_res = function_client->EndpointSetStall(ep_addr);
    ASSERT_TRUE(stall_res.ok()) << stall_res.FormatDescription();
    ASSERT_OK(stall_res.value());
  }
  fake_function->set_on_set_interface(nullptr);
  fake_function->set_set_interface_status(ZX_ERR_NOT_SUPPORTED);
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().clear_clear_stalls(); });
  {
    auto res = send_setup(set_intf_setup);
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_error());
  }
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { EXPECT_TRUE(env.dci().clear_stalls().empty()); });
  ExpectEndpointHalted(ep_addr, true, "after failing SetInterface");

  // 8. SET_CONFIGURATION(0) disables endpoints without calling ClearStall.
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().clear_clear_stalls(); });
  ASSERT_NO_FATAL_FAILURE(set_config(0));
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { EXPECT_TRUE(env.dci().clear_stalls().empty()); });
}

// Verify that if a function re-stalls an endpoint after re-initializing it (DisableEndpoint +
// ConfigureEndpoint) or clearing it during SetConfiguration or SetInterface, usb-peripheral still
// issues DCI EndpointClearStall unconditionally so hardware and stalled_eps_ stay in sync.
TEST_F(UsbPeripheralFunctionTest, ReStallDuringSetConfigurationAndSetInterfaceStillClearsStall) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  zx::result fake_function_result = BindFakeFunction();
  ASSERT_OK(fake_function_result);
  auto [fake_function, fake_function_endpoint] = std::move(fake_function_result.value());

  fidl::Arena arena;
  auto endpoints = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
  endpoints[0].direction = fdescriptor::wire::EndpointDirection::kOut;
  endpoints[0].ep_info = BulkEpInfo(arena);
  endpoints[0].max_packet_size = 512;
  auto ep_endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
  endpoints[0].endpoint = std::move(ep_endpoints.server);

  auto alloc_res =
      function_client->AllocResources(1, endpoints, fidl::VectorView<fidl::StringView>());
  ASSERT_TRUE(alloc_res.ok()) << alloc_res.FormatDescription();
  ASSERT_OK(alloc_res.value());
  uint8_t interface_num = alloc_res->value()->interface_nums[0];
  uint8_t ep_addr = alloc_res->value()->endpoint_addrs[0];

  struct {
    usb_interface_info_descriptor_t intf;
    usb_endpoint_info_descriptor_t ep;
  } __PACKED desc = {
      .intf = {
          .b_length = sizeof(usb_interface_info_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
          .b_interface_number = interface_num,
          .b_alternate_setting = 0,
          .b_num_endpoints = 1,
      },
      .ep = {
          .b_length = sizeof(usb_endpoint_info_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
          .b_endpoint_address = ep_addr,
          .bm_attributes = 2,
          .w_max_packet_size = htole16(512),
          .b_interval = 0,
      },
  };

  auto configure_res = function_client->Configure(
      fidl::VectorView<uint8_t>::FromExternal(reinterpret_cast<uint8_t*>(&desc), sizeof(desc)),
      std::move(fake_function_endpoint));
  ASSERT_TRUE(configure_res.ok()) << configure_res.FormatDescription();
  ASSERT_OK(configure_res.value());

  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  auto configure_ep = [&] {
    fidl::Arena ep_arena;
    ffunction::wire::EndpointDescriptor ep_desc = {
        .bm_attributes = 2,
        .w_max_packet_size = 512,
        .b_interval = 0,
    };
    auto cfg =
        ffunction::wire::EndpointConfiguration::Builder(ep_arena).descriptor(ep_desc).Build();
    auto res = function_client->ConfigureEndpoint(ep_addr, cfg);
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    EXPECT_OK(res.value());
  };
  auto disable_ep = [&] {
    auto res = function_client->DisableEndpoint(ep_addr);
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    EXPECT_OK(res.value());
  };
  auto stall_ep = [&] {
    auto res = function_client->EndpointSetStall(ep_addr);
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    EXPECT_OK(res.value());
  };
  auto clear_stall_ep = [&] {
    auto res = function_client->EndpointClearStall(ep_addr);
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    EXPECT_OK(res.value());
  };

  auto callback_cleanup = fit::defer([&] {
    fake_function->set_on_set_configured(nullptr);
    fake_function->set_on_set_interface(nullptr);
  });

  // 1. During SetConfiguration(1), function runs DisableEndpoint + ConfigureEndpoint (bumping
  //    ep_reset_gen_) and then stalls the endpoint before replying. SetConfiguration must still
  //    issue DCI EndpointClearStall and clear GET_STATUS halt state.
  fake_function->set_on_set_configured([&] {
    if (fake_function->configured()) {
      disable_ep();
      configure_ep();
      stall_ep();
    } else {
      disable_ep();
    }
  });
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().clear_clear_stalls(); });
  {
    fdescriptor::wire::UsbSetup set_config = {
        .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
        .w_value = 1,
        .w_index = 0,
        .w_length = 0,
    };
    auto res = dci().buffer(arena)->Control(set_config, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_OK(res.value());
  }
  dut().RunInEnvironmentTypeContext([ep_addr](UsbPeripheralTestEnvironment& env) {
    ASSERT_EQ(env.dci().clear_stalls().size(), 1u);
    EXPECT_EQ(env.dci().clear_stalls()[0], ep_addr);
  });
  ExpectEndpointHalted(ep_addr, false, "after SetConfiguration re-stall");

  fdescriptor::wire::UsbSetup set_intf_setup = {
      .bm_request_type = fdescriptor::EndpointDirection::kOut |
                         fdescriptor::RequestRecipient::kInterface |
                         fdescriptor::RequestType::kStandard,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface),
      .w_value = 0,
      .w_index = interface_num,
      .w_length = 0,
  };

  // 2. During SetInterface, function runs DisableEndpoint + ConfigureEndpoint and then re-stalls
  //    the endpoint. SetInterface must still issue DCI EndpointClearStall.
  fake_function->set_on_set_interface([&](uint8_t, uint8_t) {
    disable_ep();
    configure_ep();
    stall_ep();
  });
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().clear_clear_stalls(); });
  {
    auto res = dci().buffer(arena)->Control(set_intf_setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_OK(res.value());
  }
  dut().RunInEnvironmentTypeContext([ep_addr](UsbPeripheralTestEnvironment& env) {
    ASSERT_EQ(env.dci().clear_stalls().size(), 1u);
    EXPECT_EQ(env.dci().clear_stalls()[0], ep_addr);
  });
  ExpectEndpointHalted(ep_addr, false, "after SetInterface re-init then re-stall");

  // 3. During SetInterface, function calls EndpointClearStall (bumping ep_reset_gen_) and then
  //    re-stalls the endpoint. SetInterface must still issue a second DCI EndpointClearStall.
  fake_function->set_on_set_interface([&](uint8_t, uint8_t) {
    clear_stall_ep();
    stall_ep();
  });
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().clear_clear_stalls(); });
  {
    auto res = dci().buffer(arena)->Control(set_intf_setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_OK(res.value());
  }
  dut().RunInEnvironmentTypeContext([ep_addr](UsbPeripheralTestEnvironment& env) {
    ASSERT_EQ(env.dci().clear_stalls().size(), 2u);
    EXPECT_EQ(env.dci().clear_stalls()[0], ep_addr);
    EXPECT_EQ(env.dci().clear_stalls()[1], ep_addr);
  });
  ExpectEndpointHalted(ep_addr, false, "after SetInterface clear then re-stall");
}

// Verify issue-order sequencing for async UsbDciConfigureEndpoint:
// 1. Pipelined ConfigureEndpoint + SET_FEATURE(ENDPOINT_HALT) preserves stalled_eps_ regardless of
//    which DCI call completes first.
// 2. A stale async ConfigureEndpoint completing after disconnect/reconnect does not corrupt
//    enabled_eps_ and does not cause a spurious EndpointClearStall on the next SET_CONFIGURATION.
TEST_F(UsbPeripheralFunctionTest, AsyncConfigureEndpointOrderingPreservesStallAndEnabledState) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  zx::result fake_function_result = BindFakeFunction();
  ASSERT_OK(fake_function_result);
  auto [fake_function, fake_function_endpoint] = std::move(fake_function_result.value());

  fidl::Arena arena;
  auto endpoints = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
  endpoints[0].direction = fdescriptor::wire::EndpointDirection::kOut;
  endpoints[0].ep_info = BulkEpInfo(arena);
  endpoints[0].max_packet_size = 512;
  auto ep_endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
  endpoints[0].endpoint = std::move(ep_endpoints.server);

  auto alloc_res =
      function_client->AllocResources(1, endpoints, fidl::VectorView<fidl::StringView>());
  ASSERT_TRUE(alloc_res.ok()) << alloc_res.FormatDescription();
  ASSERT_OK(alloc_res.value());
  uint8_t interface_num = alloc_res->value()->interface_nums[0];
  uint8_t ep_addr = alloc_res->value()->endpoint_addrs[0];

  struct {
    usb_interface_info_descriptor_t intf;
    usb_endpoint_info_descriptor_t ep;
  } __PACKED desc = {
      .intf = {
          .b_length = sizeof(usb_interface_info_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
          .b_interface_number = interface_num,
          .b_alternate_setting = 0,
          .b_num_endpoints = 1,
      },
      .ep = {
          .b_length = sizeof(usb_endpoint_info_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
          .b_endpoint_address = ep_addr,
          .bm_attributes = 2,
          .w_max_packet_size = htole16(512),
          .b_interval = 0,
      },
  };

  auto configure_res = function_client->Configure(
      fidl::VectorView<uint8_t>::FromExternal(reinterpret_cast<uint8_t*>(&desc), sizeof(desc)),
      std::move(fake_function_endpoint));
  ASSERT_TRUE(configure_res.ok()) << configure_res.FormatDescription();
  ASSERT_OK(configure_res.value());

  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  fdescriptor::wire::UsbSetup set_config = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 0,
  };
  {
    auto res = dci().buffer(arena)->Control(set_config, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_OK(res.value());
  }

  fdescriptor::wire::UsbSetup halt_setup = {
      .bm_request_type = fdescriptor::EndpointDirection::kOut |
                         fdescriptor::RequestRecipient::kEndpoint |
                         fdescriptor::RequestType::kStandard,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetFeature),
      .w_value = fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt),
      .w_index = ep_addr,
      .w_length = 0,
  };

  auto configure_ep_sync = [&] {
    fidl::Arena ep_arena;
    ffunction::wire::EndpointDescriptor ep_desc = {
        .bm_attributes = 2,
        .w_max_packet_size = 512,
        .b_interval = 0,
    };
    auto cfg =
        ffunction::wire::EndpointConfiguration::Builder(ep_arena).descriptor(ep_desc).Build();
    auto res = function_client->ConfigureEndpoint(ep_addr, cfg);
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    EXPECT_OK(res.value());
  };

  std::mutex async_lock;
  std::optional<FakeDevice::ConfigureEndpointCompleterAsync> held_configure;
  std::optional<FakeDevice::EndpointSetStallCompleterAsync> held_set_stall;
  auto async_cleanup = fit::defer([&] {
    fake_function->set_on_set_configured(nullptr);
    dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
      env.dci().set_on_configure_endpoint_async(nullptr);
      env.dci().set_on_endpoint_set_stall_async(nullptr);
      env.dci().set_fail_stop_status(ZX_OK);
    });
    std::optional<FakeDevice::ConfigureEndpointCompleterAsync> cfg_to_reply;
    std::optional<FakeDevice::EndpointSetStallCompleterAsync> stall_to_reply;
    {
      std::scoped_lock lock(async_lock);
      cfg_to_reply = std::move(held_configure);
      held_configure.reset();
      stall_to_reply = std::move(held_set_stall);
      held_set_stall.reset();
    }
    if (cfg_to_reply.has_value()) {
      cfg_to_reply->ReplySuccess();
    }
    if (stall_to_reply.has_value()) {
      stall_to_reply->ReplySuccess();
    }
  });

  // 1a. Pipelined ConfigureEndpoint + SET_FEATURE(ENDPOINT_HALT) where EndpointSetStall completes
  //     BEFORE ConfigureEndpoint: ConfigureEndpoint's later completion must not erase stalled_eps_.
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().set_on_configure_endpoint_async(
        [&](uint8_t, FakeDevice::ConfigureEndpointCompleterAsync completer) {
          std::scoped_lock lock(async_lock);
          held_configure.emplace(std::move(completer));
        });
  });

  auto configure_future_1 = std::async(std::launch::async, configure_ep_sync);
  dut().runtime().RunUntil([&] {
    std::scoped_lock lock(async_lock);
    return held_configure.has_value();
  });

  {
    auto res = dci().buffer(arena)->Control(halt_setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_OK(res.value());
  }
  ExpectEndpointHalted(ep_addr, true, "stalled while ConfigureEndpoint in flight");

  {
    std::optional<FakeDevice::ConfigureEndpointCompleterAsync> to_reply;
    {
      std::scoped_lock lock(async_lock);
      to_reply = std::move(held_configure);
      held_configure.reset();
    }
    ASSERT_TRUE(to_reply.has_value());
    to_reply->ReplySuccess();
  }
  configure_future_1.get();
  ExpectEndpointHalted(ep_addr, true,
                       "stall preserved after pipelined ConfigureEndpoint completes second");

  // Reset endpoint to disabled before the next sub-case.
  {
    auto res = function_client->DisableEndpoint(ep_addr);
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_OK(res.value());
  }
  ExpectEndpointHalted(ep_addr, false, "cleared by DisableEndpoint");

  // 1b. Pipelined ConfigureEndpoint + SET_FEATURE(ENDPOINT_HALT) where ConfigureEndpoint completes
  //     BEFORE EndpointSetStall: EndpointSetStall's higher seq must still insert into stalled_eps_.
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().set_on_endpoint_set_stall_async(
        [&](uint8_t, FakeDevice::EndpointSetStallCompleterAsync completer) {
          std::scoped_lock lock(async_lock);
          held_set_stall.emplace(std::move(completer));
        });
  });

  auto configure_future_2 = std::async(std::launch::async, configure_ep_sync);
  dut().runtime().RunUntil([&] {
    std::scoped_lock lock(async_lock);
    return held_configure.has_value();
  });

  auto halt_future = std::async(std::launch::async, [&] {
    fidl::Arena halt_arena;
    auto res = dci().buffer(halt_arena)->Control(halt_setup, fidl::VectorView<uint8_t>());
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    if (res.ok()) {
      EXPECT_OK(res.value());
    }
  });
  dut().runtime().RunUntil([&] {
    std::scoped_lock lock(async_lock);
    return held_set_stall.has_value();
  });

  {
    std::optional<FakeDevice::ConfigureEndpointCompleterAsync> to_reply;
    {
      std::scoped_lock lock(async_lock);
      to_reply = std::move(held_configure);
      held_configure.reset();
    }
    ASSERT_TRUE(to_reply.has_value());
    to_reply->ReplySuccess();
  }
  configure_future_2.get();

  {
    std::optional<FakeDevice::EndpointSetStallCompleterAsync> to_reply;
    {
      std::scoped_lock lock(async_lock);
      to_reply = std::move(held_set_stall);
      held_set_stall.reset();
    }
    ASSERT_TRUE(to_reply.has_value());
    to_reply->ReplySuccess();
  }
  halt_future.get();
  ExpectEndpointHalted(ep_addr, true,
                       "stall preserved when ConfigureEndpoint completes before pipelined stall");

  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    env.dci().set_on_endpoint_set_stall_async(nullptr);
  });
  {
    auto res = function_client->DisableEndpoint(ep_addr);
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_OK(res.value());
  }

  // 2. Stale async ConfigureEndpoint completing after disconnect + reconnect must not set
  //    enabled_eps_ = true; the next SET_CONFIGURATION(1)'s ConfigureEndpoint must still see a
  //    disabled -> enabled transition and avoid a spurious fallback EndpointClearStall.
  auto stale_configure_future = std::async(std::launch::async, configure_ep_sync);
  dut().runtime().RunUntil([&] {
    std::scoped_lock lock(async_lock);
    return held_configure.has_value();
  });

  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    env.dci().set_on_configure_endpoint_async(nullptr);
  });
  ASSERT_OK(dci()->SetConnected(false).status());
  ExpectState(UsbPeripheral::DeviceState::kPeripheralReady);
  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  // Release the stale ConfigureEndpoint after reconnect.
  {
    std::optional<FakeDevice::ConfigureEndpointCompleterAsync> to_reply;
    {
      std::scoped_lock lock(async_lock);
      to_reply = std::move(held_configure);
      held_configure.reset();
    }
    ASSERT_TRUE(to_reply.has_value());
    to_reply->ReplySuccess();
  }
  stale_configure_future.get();

  // On the next SET_CONFIGURATION(1), the function calls ConfigureEndpoint (without DisableEndpoint
  // first). Because the stale completion did not corrupt enabled_eps_, this transitions disabled ->
  // enabled, increments ep_reset_gen_, and skips fallback EndpointClearStall.
  fake_function->set_on_set_configured([&] {
    if (fake_function->configured()) {
      configure_ep_sync();
    }
  });
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().clear_clear_stalls(); });
  {
    auto res = dci().buffer(arena)->Control(set_config, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_OK(res.value());
  }
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { EXPECT_TRUE(env.dci().clear_stalls().empty()); });

  // 3. Even if DCI StopController() returns an error during FunctionUnregistered (Deconfigure),
  //    enabled_eps_ and stalled_eps_ are cleared unconditionally so re-registering and
  //    re-configuring the endpoint transitions disabled -> enabled without spurious ClearStall.
  {
    auto stall_res = function_client->EndpointSetStall(ep_addr);
    ASSERT_TRUE(stall_res.ok()) << stall_res.FormatDescription();
    ASSERT_OK(stall_res.value());
  }
  ExpectEndpointHalted(ep_addr, true, "stalled before Deconfigure with failing StopController");
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().set_fail_stop_status(ZX_ERR_IO); });
  {
    auto deconf_res = function_client->Deconfigure();
    ASSERT_TRUE(deconf_res.ok()) << deconf_res.FormatDescription();
    ASSERT_OK(deconf_res.value());
  }
  ExpectState(UsbPeripheral::DeviceState::kWaitForFunctionBind);
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().set_fail_stop_status(ZX_OK); });

  zx::result fake_function_result_2 = BindFakeFunction();
  ASSERT_OK(fake_function_result_2);
  auto [fake_function_2, fake_function_endpoint_2] = std::move(fake_function_result_2.value());
  fake_function_2->set_on_set_configured([&] {
    if (fake_function_2->configured()) {
      configure_ep_sync();
    }
  });
  auto cleanup_fake_2 = fit::defer([&] { fake_function_2->set_on_set_configured(nullptr); });
  {
    auto reconf_res = function_client->Configure(
        fidl::VectorView<uint8_t>::FromExternal(reinterpret_cast<uint8_t*>(&desc), sizeof(desc)),
        std::move(fake_function_endpoint_2));
    ASSERT_TRUE(reconf_res.ok()) << reconf_res.FormatDescription();
    ASSERT_OK(reconf_res.value());
  }
  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().clear_clear_stalls(); });
  {
    auto res = dci().buffer(arena)->Control(set_config, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_OK(res.value());
  }
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { EXPECT_TRUE(env.dci().clear_stalls().empty()); });
  ExpectEndpointHalted(ep_addr, false, "cleared across failed StopController");
}

// Test that CompleteFunctionsTeardown() disconnects all allocated endpoints without
// sweeping unallocated endpoints or calling UsbDci.CancelAll when DisconnectEndpoint succeeds.
TEST_F(UsbPeripheralFunctionTest, ClearFunctionsDisconnectsOnlyAllocatedEndpoints) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  zx::result<uint8_t> configure_result = ConfigureDefaultFunction(function_client, arena);
  ASSERT_OK(configure_result);
  uint8_t ep_addr = configure_result.value();

  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    env.dci().clear_cancelled_endpoints();
    env.dci().clear_disconnected_endpoints();
  });

  auto peripheral_client = ConnectPeripheral();
  ASSERT_OK(peripheral_client);

  auto clear_res = peripheral_client.value()->ClearFunctions();
  ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();

  dut().runtime().RunUntilIdle();
  ExpectState(UsbPeripheral::DeviceState::kNoConfiguration);

  dut().RunInEnvironmentTypeContext([ep_addr](UsbPeripheralTestEnvironment& env) {
    auto cancelled = env.dci().cancelled_endpoints();
    auto disconnected = env.dci().disconnected_endpoints();
    // Only allocated function endpoints should be disconnected; EP0 is reset in StopController().
    EXPECT_TRUE(cancelled.empty());
    EXPECT_THAT(disconnected, testing::ElementsAre(ep_addr));
  });
}

// Test that CompleteFunctionsTeardown() falls back to UsbDci.CancelAll when
// UsbDci.DisconnectEndpoint returns ZX_ERR_NOT_SUPPORTED.
TEST_F(UsbPeripheralFunctionTest, ClearFunctionsFallsBackToCancelAllWhenDisconnectUnsupported) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  zx::result<uint8_t> configure_result = ConfigureDefaultFunction(function_client, arena);
  ASSERT_OK(configure_result);
  uint8_t ep_addr = configure_result.value();

  auto reset_dci = fit::defer([&] {
    dut().RunInEnvironmentTypeContext(
        [](UsbPeripheralTestEnvironment& env) { env.dci().set_fail_disconnect_status(ZX_OK); });
  });
  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    env.dci().clear_cancelled_endpoints();
    env.dci().clear_disconnected_endpoints();
    env.dci().set_fail_disconnect_status(ZX_ERR_NOT_SUPPORTED);
  });

  auto peripheral_client = ConnectPeripheral();
  ASSERT_OK(peripheral_client);

  auto clear_res = peripheral_client.value()->ClearFunctions();
  ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();

  ExpectState(UsbPeripheral::DeviceState::kNoConfiguration);

  dut().RunInEnvironmentTypeContext([ep_addr](UsbPeripheralTestEnvironment& env) {
    EXPECT_THAT(env.dci().cancelled_endpoints(), testing::ElementsAre(ep_addr));
    EXPECT_TRUE(env.dci().disconnected_endpoints().empty());
  });
}

// Test that CompleteFunctionsTeardown() does not fall back to UsbDci.CancelAll when
// UsbDci.DisconnectEndpoint fails with an error other than ZX_ERR_NOT_SUPPORTED.
TEST_F(UsbPeripheralFunctionTest, ClearFunctionsDoesNotFallbackToCancelAllOnDisconnectError) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  zx::result<uint8_t> configure_result = ConfigureDefaultFunction(function_client, arena);
  ASSERT_OK(configure_result);

  auto reset_dci = fit::defer([&] {
    dut().RunInEnvironmentTypeContext(
        [](UsbPeripheralTestEnvironment& env) { env.dci().set_fail_disconnect_status(ZX_OK); });
  });
  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    env.dci().clear_cancelled_endpoints();
    env.dci().clear_disconnected_endpoints();
    env.dci().set_fail_disconnect_status(ZX_ERR_CANCELED);
  });

  auto peripheral_client = ConnectPeripheral();
  ASSERT_OK(peripheral_client);

  auto clear_res = peripheral_client.value()->ClearFunctions();
  ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();

  ExpectState(UsbPeripheral::DeviceState::kNoConfiguration);

  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    EXPECT_TRUE(env.dci().cancelled_endpoints().empty());
    EXPECT_TRUE(env.dci().disconnected_endpoints().empty());
  });
}

TEST_F(UsbPeripheralFunctionTest, RejectConfigureWhileStopping) {
  // Connect peripheral so we can call ClearFunctions().
  zx::result peripheral_client_result = ConnectPeripheral();
  ASSERT_OK(peripheral_client_result);
  auto peripheral_client = std::move(peripheral_client_result.value());

  // Connect function and allocate resources.
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  zx::result fake_function_result = BindFakeFunction();
  ASSERT_OK(fake_function_result);
  auto [fake_function, fake_function_endpoint] = std::move(fake_function_result.value());

  // Intercept SetConfigured(false) to stall teardown in kStopping state.
  std::mutex completer_lock;
  std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> saved_completer;
  fake_function->set_on_set_configured_async(
      [&](bool configured, FakeUsbFunction::SetConfiguredCompleterAsync completer) {
        if (!configured) {
          std::lock_guard lock(completer_lock);
          saved_completer = std::move(completer);
        } else {
          completer.ReplySuccess();
        }
      });

  fidl::WireResult alloc_res = function_client->AllocResources(1, {}, {});
  ASSERT_TRUE(alloc_res.ok()) << alloc_res.status_string();
  ASSERT_TRUE(alloc_res->is_ok()) << zx_status_get_string(alloc_res->error_value());
  uint8_t interface_num = alloc_res->value()->interface_nums[0];

  usb_interface_info_descriptor_t intf_desc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = interface_num,
      .b_alternate_setting = 0,
      .b_num_endpoints = 0,
      .b_interface_class = 8,
      .b_interface_sub_class = 6,
      .b_interface_protocol = 80,
      .i_interface = 0,
  };
  std::vector<uint8_t> descriptors(sizeof(intf_desc));
  memcpy(descriptors.data(), &intf_desc, sizeof(intf_desc));

  // Configure first to set up the topology.
  {
    fidl::WireResult result = function_client->Configure(
        fidl::VectorView<uint8_t>::FromExternal(descriptors.data(), descriptors.size()),
        std::move(fake_function_endpoint));
    ASSERT_TRUE(result.ok()) << result.FormatDescription();
    ASSERT_TRUE(result->is_ok());
  }
  ExpectState(UsbPeripheral::DeviceState::kPeripheralReady);

  // Clear functions asynchronously on a background thread. This is necessary because
  // ClearFunctions() is a synchronous FIDL call that blocks waiting for SetConfigured(false)
  // to complete, which is held open by saved_completer. Calling it on a background thread
  // keeps the main test thread free to issue a concurrent Configure() call and verify it is
  // rejected with ZX_ERR_BAD_STATE while in kStopping, before completing saved_completer.
  auto clear_promise = std::async(std::launch::async, [&]() {
    auto clear_res = peripheral_client->ClearFunctions();
    EXPECT_TRUE(clear_res.ok()) << clear_res.FormatDescription();
  });
  // completer_cleanup is declared after clear_promise so that upon test failure or exception,
  // its destructor runs before ~future() blocks waiting on ClearFunctions().
  auto completer_cleanup = fit::defer([&]() {
    fake_function->set_on_set_configured_async(nullptr);
    std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> completer_to_run;
    {
      std::lock_guard lock(completer_lock);
      completer_to_run = std::move(saved_completer);
      saved_completer.reset();
    }
    if (completer_to_run.has_value()) {
      completer_to_run->ReplySuccess();
    }
  });

  // Wait until FakeUsbFunction receives SetConfigured(false).
  dut().runtime().RunUntil([&]() {
    std::lock_guard lock(completer_lock);
    return saved_completer.has_value();
  });

  // The state is now kClearingFunctions (since unconfiguring is asynchronous).
  WaitUntilState(UsbPeripheral::DeviceState::kClearingFunctions);

  // While in kClearingFunctions, attempt to call Configure.
  // Note: we need new endpoints for a configure call.
  zx::result endpoints = fidl::CreateEndpoints<ffunction::UsbFunctionInterface>();
  ASSERT_OK(endpoints);
  auto second_fake = std::make_shared<FakeUsbFunction>();
  second_fake->Bind(dut().runtime().StartBackgroundDispatcher(), std::move(endpoints->server));

  fidl::WireResult second_configure_res = function_client->Configure(
      fidl::VectorView<uint8_t>::FromExternal(descriptors.data(), descriptors.size()),
      std::move(endpoints->client));

  ASSERT_TRUE(second_configure_res.ok()) << second_configure_res.FormatDescription();
  // Assert that configuration is rejected with ZX_ERR_BAD_STATE.
  EXPECT_TRUE(second_configure_res->is_error());
  EXPECT_EQ(second_configure_res->error_value(), ZX_ERR_BAD_STATE);

  // Complete the SetConfigured(false) call to resume/finish teardown.
  {
    std::lock_guard lock(completer_lock);
    ASSERT_TRUE(saved_completer.has_value());
  }
  completer_cleanup.call();

  // Wait for the ClearFunctions call to complete on the background thread.
  clear_promise.get();
  dut().runtime().RunUntilIdle();
}

// Test that calling SetConfigured(false) on a function whose interface is not registered or
// already unbound succeeds as a no-op with ZX_OK rather than failing with ZX_ERR_BAD_STATE.
TEST_F(UsbPeripheralFunctionTest, UnconfiguredFunctionUnconfigureSucceedsAsNoOp) {
  // Add a function without calling Configure() or binding an interface.
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);

  // Clear functions while the function is not yet bound to an interface.
  // This triggers SetConfigured(false) in UsbPeripheral::ClearFunctions().
  auto peripheral_client = ConnectPeripheral();
  ASSERT_OK(peripheral_client);

  auto clear_res = peripheral_client.value()->ClearFunctions();
  ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();

  dut().runtime().RunUntilIdle();
  ExpectState(UsbPeripheral::DeviceState::kNoConfiguration);
}

// Test that calling SetConfigured(false) on a function whose interface unbinds or closes
// concurrently (e.g. during disconnect/suspend when the child function driver unbinds)
// succeeds cleanly with ZX_OK rather than failing with ZX_ERR_CANCELED.
TEST_F(UsbPeripheralFunctionTest, FunctionUnbindDuringDeconfigureSucceedsCleanly) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  zx::result<uint8_t> configure_result = ConfigureDefaultFunction(function_client, arena);
  ASSERT_OK(configure_result);

  // Now simulate the function unbinding its interface while ClearFunctions (SetConfigured(false))
  // runs.
  auto peripheral_client = ConnectPeripheral();
  ASSERT_OK(peripheral_client);

  // Close the function client channel, which triggers empty_set_handler and AsyncTeardown on
  // function_intf_.
  function_client = {};

  auto clear_res = peripheral_client.value()->ClearFunctions();
  ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();

  dut().runtime().RunUntilIdle();
  ExpectState(UsbPeripheral::DeviceState::kNoConfiguration);
}

TEST_F(UsbPeripheralFunctionTest, EndpointRecipientControlRequestsHandling) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  zx::result fake_function_result = BindFakeFunction();
  ASSERT_OK(fake_function_result);
  auto [fake_function, fake_function_endpoint] = std::move(fake_function_result.value());

  fidl::Arena arena;
  auto endpoints = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
  auto ep_endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
  endpoints[0].direction = fdescriptor::wire::EndpointDirection::kIn;
  endpoints[0].ep_info = BulkEpInfo(arena);
  endpoints[0].max_packet_size = 512;
  endpoints[0].endpoint = std::move(ep_endpoints.server);

  fidl::WireResult alloc_res = function_client->AllocResources(1, endpoints, {});
  ASSERT_TRUE(alloc_res.ok()) << alloc_res.status_string();
  ASSERT_TRUE(alloc_res->is_ok()) << zx_status_get_string(alloc_res->error_value());
  uint8_t interface_num = alloc_res->value()->interface_nums[0];
  uint8_t allocated_ep = alloc_res->value()->endpoint_addrs[0];

  usb_interface_info_descriptor_t intf_desc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = interface_num,
      .b_alternate_setting = 0,
      .b_num_endpoints = 1,
      .b_interface_class = 8,
      .b_interface_sub_class = 6,
      .b_interface_protocol = 80,
      .i_interface = 0,
  };

  std::vector<uint8_t> descriptors(sizeof(intf_desc));
  memcpy(descriptors.data(), &intf_desc, sizeof(intf_desc));

  fidl::WireResult configure_res = function_client->Configure(
      fidl::VectorView<uint8_t>::FromExternal(descriptors.data(), descriptors.size()),
      std::move(fake_function_endpoint));
  ASSERT_TRUE(configure_res.ok()) << configure_res.FormatDescription();
  ASSERT_OK(configure_res.value());

  ExpectControllerStarted(true);
  ASSERT_OK(dci()->SetConnected(true).status());

  std::vector<uint8_t> unused;

  // Set configuration 1 to move device out of unconfigured state.
  fdescriptor::wire::UsbSetup setup = {
      .bm_request_type = fdescriptor::EndpointDirection::kOut |
                         fdescriptor::RequestRecipient::kDevice |
                         fdescriptor::RequestType::kStandard,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 0,
  };
  fidl::WireUnownedResult config_res =
      dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));
  ASSERT_TRUE(config_res.ok()) << config_res.FormatDescription();
  ASSERT_OK(config_res.value());

  // 1. GET_STATUS on EP0 OUT (0x00) should succeed and return status 0.
  setup = {
      .bm_request_type = fdescriptor::EndpointDirection::kIn |
                         fdescriptor::RequestRecipient::kEndpoint |
                         fdescriptor::RequestType::kStandard,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus),
      .w_value = 0,
      .w_index = 0x00,
      .w_length = 2,
  };
  auto ep0_out_status_res =
      dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));
  ASSERT_TRUE(ep0_out_status_res.ok()) << ep0_out_status_res.FormatDescription();
  ASSERT_OK(ep0_out_status_res.value());
  ASSERT_EQ(ep0_out_status_res.value()->read.size(), 2u);
  EXPECT_EQ(ep0_out_status_res.value()->read[0], 0);
  EXPECT_EQ(ep0_out_status_res.value()->read[1], 0);

  // 2. GET_STATUS on EP0 IN (0x80) should succeed and return status 0 (not ZX_ERR_NOT_FOUND).
  setup.w_index = 0x80;
  auto ep0_in_status_res =
      dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));
  ASSERT_TRUE(ep0_in_status_res.ok()) << ep0_in_status_res.FormatDescription();
  ASSERT_OK(ep0_in_status_res.value());
  ASSERT_EQ(ep0_in_status_res.value()->read.size(), 2u);
  EXPECT_EQ(ep0_in_status_res.value()->read[0], 0);
  EXPECT_EQ(ep0_in_status_res.value()->read[1], 0);

  // 3. SET_FEATURE(ENDPOINT_HALT) on unallocated endpoint (e.g. 0x02) should return
  // ZX_ERR_NOT_FOUND without invoking UsbDciCancelAll or UsbDciEndpointSetStall.
  setup = {
      .bm_request_type = fdescriptor::EndpointDirection::kOut |
                         fdescriptor::RequestRecipient::kEndpoint |
                         fdescriptor::RequestType::kStandard,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetFeature),
      .w_value = fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt),
      .w_index = 0x02,
      .w_length = 0,
  };
  auto unalloc_set_feature_res =
      dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));
  ASSERT_TRUE(unalloc_set_feature_res.ok()) << unalloc_set_feature_res.FormatDescription();
  ASSERT_TRUE(unalloc_set_feature_res.value().is_error());
  EXPECT_EQ(unalloc_set_feature_res.value().error_value(), ZX_ERR_NOT_FOUND);

  // 4. SET_FEATURE(ENDPOINT_HALT) on allocated endpoint should succeed.
  setup.w_index = allocated_ep;
  auto alloc_set_feature_res =
      dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));
  ASSERT_TRUE(alloc_set_feature_res.ok()) << alloc_set_feature_res.FormatDescription();
  ASSERT_OK(alloc_set_feature_res.value());

  // Verify GET_STATUS on allocated endpoint reports halted (status == 1).
  setup = {
      .bm_request_type = fdescriptor::EndpointDirection::kIn |
                         fdescriptor::RequestRecipient::kEndpoint |
                         fdescriptor::RequestType::kStandard,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus),
      .w_value = 0,
      .w_index = allocated_ep,
      .w_length = 2,
  };
  auto alloc_status_res =
      dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));
  ASSERT_TRUE(alloc_status_res.ok()) << alloc_status_res.FormatDescription();
  ASSERT_OK(alloc_status_res.value());
  ASSERT_EQ(alloc_status_res.value()->read.size(), 2u);
  EXPECT_EQ(alloc_status_res.value()->read[0], 1);
  EXPECT_EQ(alloc_status_res.value()->read[1], 0);

  // 5. CLEAR_FEATURE(ENDPOINT_HALT) on allocated endpoint should succeed.
  setup = {
      .bm_request_type = fdescriptor::EndpointDirection::kOut |
                         fdescriptor::RequestRecipient::kEndpoint |
                         fdescriptor::RequestType::kStandard,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature),
      .w_value = fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt),
      .w_index = allocated_ep,
      .w_length = 0,
  };
  auto alloc_clear_feature_res =
      dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));
  ASSERT_TRUE(alloc_clear_feature_res.ok()) << alloc_clear_feature_res.FormatDescription();
  ASSERT_OK(alloc_clear_feature_res.value());

  // Verify GET_STATUS on allocated endpoint reports cleared (status == 0).
  setup = {
      .bm_request_type = fdescriptor::EndpointDirection::kIn |
                         fdescriptor::RequestRecipient::kEndpoint |
                         fdescriptor::RequestType::kStandard,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus),
      .w_value = 0,
      .w_index = allocated_ep,
      .w_length = 2,
  };
  alloc_status_res =
      dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));
  ASSERT_TRUE(alloc_status_res.ok()) << alloc_status_res.FormatDescription();
  ASSERT_OK(alloc_status_res.value());
  ASSERT_EQ(alloc_status_res.value()->read.size(), 2u);
  EXPECT_EQ(alloc_status_res.value()->read[0], 0);
  EXPECT_EQ(alloc_status_res.value()->read[1], 0);
}

TEST_F(UnmanagedUsbPeripheralTest, InspectPeripheralStateAndFunctions) {
  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    env.dci().SetHardwareInfo(
        {
            {.ep_address = 0x81,
             .max_packet_size_limit = 1024,
             .supported_types = {FakeDevice::EpType::kBulk, FakeDevice::EpType::kInterrupt}},
            {.ep_address = 0x01,
             .max_packet_size_limit = 512,
             .supported_types = {FakeDevice::EpType::kBulk}},
        },
        /*supports_dynamic=*/true);
  });

  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  zx::result fake_function_result = BindFakeFunction();
  ASSERT_OK(fake_function_result);
  auto [fake_function, fake_function_endpoint] = std::move(fake_function_result.value());

  fidl::Arena arena;
  auto endpoints = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
  auto ep_endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
  endpoints[0].direction = fdescriptor::wire::EndpointDirection::kIn;
  endpoints[0].ep_info = BulkEpInfo(arena);
  endpoints[0].max_packet_size = 512;
  endpoints[0].endpoint = std::move(ep_endpoints.server);

  fidl::WireResult alloc_res = function_client->AllocResources(1, endpoints, {});
  ASSERT_TRUE(alloc_res.ok()) << alloc_res.status_string();
  ASSERT_TRUE(alloc_res->is_ok()) << zx_status_get_string(alloc_res->error_value());
  uint8_t interface_num = alloc_res->value()->interface_nums[0];

  usb_interface_info_descriptor_t intf_desc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = interface_num,
      .b_alternate_setting = 0,
      .b_num_endpoints = 1,
      .b_interface_class = 8,
      .b_interface_sub_class = 6,
      .b_interface_protocol = 80,
      .i_interface = 0,
  };
  std::vector<uint8_t> descriptors(sizeof(intf_desc));
  memcpy(descriptors.data(), &intf_desc, sizeof(intf_desc));

  fidl::WireResult configure_res = function_client->Configure(
      fidl::VectorView<uint8_t>::FromExternal(descriptors.data(), descriptors.size()),
      std::move(fake_function_endpoint));
  ASSERT_TRUE(configure_res.ok()) << configure_res.FormatDescription();
  ASSERT_OK(configure_res.value());

  ExpectControllerStarted(true);
  ASSERT_OK(dci()->SetSpeed(fdescriptor::UsbSpeed::kSuper).status());
  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  // Note: SetConnected(true) enters kHostConnected only after SetConfiguration in real hardware or
  // immediately in legacy path depending on state; verify enumerating matches
  // (connected_ && state_ != kHostConnected).
  fdescriptor::wire::UsbSetup setup{
      .bm_request_type = fdescriptor::EndpointDirection::kOut |
                         fdescriptor::RequestRecipient::kDevice |
                         fdescriptor::RequestType::kStandard,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 0,
  };
  std::vector<uint8_t> unused;
  auto config_res =
      dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));
  ASSERT_TRUE(config_res.ok()) << config_res.FormatDescription();
  ASSERT_OK(config_res.value());

  // Verify inspect state when connected & configured, including hardware_info and interface_mask.
  dut().RunInDriverContext([interface_num](UsbPeripheral& peripheral) {
    auto hierarchy = usb_inspect::ReadHierarchyFromInspector(peripheral.inspector());

    auto* hw_info = hierarchy.GetByPath({"usb-peripheral", "hardware_info"});
    ASSERT_THAT(hw_info, ::testing::NotNull());
    EXPECT_THAT(*hw_info,
                NodeMatches(PropertyList(Contains(BoolIs("supports_dynamic_ep_sizing", true)))));

    auto* ep_in = hierarchy.GetByPath({"usb-peripheral", "hardware_info", "ep_0x81"});
    ASSERT_THAT(ep_in, ::testing::NotNull());
    EXPECT_THAT(
        *ep_in,
        NodeMatches(PropertyList(AllOf(Contains(UintIs("max_packet_size_limit", 1024)),
                                       Contains(StringIs("supported_types", "bulk, interrupt"))))));

    auto* ep_out = hierarchy.GetByPath({"usb-peripheral", "hardware_info", "ep_0x01"});
    ASSERT_THAT(ep_out, ::testing::NotNull());
    EXPECT_THAT(*ep_out,
                NodeMatches(PropertyList(AllOf(Contains(UintIs("max_packet_size_limit", 512)),
                                               Contains(StringIs("supported_types", "bulk"))))));

    auto* periph_state = hierarchy.GetByPath({"usb-peripheral", "peripheral_state"});
    ASSERT_THAT(periph_state, ::testing::NotNull());
    EXPECT_THAT(
        *periph_state,
        NodeMatches(PropertyList(AllOf(
            Contains(BoolIs("unconfiguring_functions", false)),
            Contains(BoolIs("clear_in_progress", false)), Contains(BoolIs("enumerating", false)),
            Contains(UintIs("host_connect_count", 1)), Contains(UintIs("host_disconnect_count", 0)),
            Contains(UintIs("unconfigure_all_count", 0)),
            Contains(UintIs("unconfigure_all_error_count", 0)),
            Contains(IntIs("last_unconfigure_all_duration_ns", 0)),
            Contains(IntIs("max_unconfigure_all_duration_ns", 0)),
            Contains(UintIs("active_functions_count", 1)),
            Contains(StringIs("device_state", "kHostConnected"))))));

    auto* func_node = hierarchy.GetByPath({"usb-peripheral", "functions", "function-000"});
    ASSERT_THAT(func_node, ::testing::NotNull());
    EXPECT_THAT(
        *func_node,
        NodeMatches(PropertyList(AllOf(
            Contains(UintIs("interface_mask", 1u << interface_num)),
            Contains(BoolIs("registered", true)), Contains(BoolIs("configured", true)),
            Contains(BoolIs("unconfigure_in_flight", false)), Contains(UintIs("num_interfaces", 1)),
            Contains(IntIs("last_unconfigure_duration_ns", 0)),
            Contains(UintIs("unconfigure_error_count", 0))))));

    auto* dci_node = hierarchy.GetByPath({"usb-peripheral", "dci_metrics"});
    ASSERT_THAT(dci_node, ::testing::NotNull());
    EXPECT_THAT(*dci_node,
                NodeMatches(PropertyList(AllOf(Contains(UintIs("connect_count", 1)),
                                               Contains(UintIs("disconnect_count", 0)),
                                               Contains(UintIs("set_configuration_count", 1))))));
  });

  // Make SetConfigured(false) fail with ZX_ERR_IO so both per-function unconfigure_error_count
  // and peripheral unconfigure_all_error_count are exercised and verified.
  fake_function->set_set_configured_status(ZX_ERR_IO);

  // Disconnect host and verify post-unconfigure metrics + SetSpeed counter stability
  ASSERT_OK(dci()->SetConnected(false).status());
  ASSERT_OK(dci()->SetSpeed(fdescriptor::UsbSpeed::kUndefined).status());
  ExpectState(UsbPeripheral::DeviceState::kPeripheralReady);

  fidl::WireResult deconfig_res = function_client->Deconfigure();
  ASSERT_TRUE(deconfig_res.ok()) << deconfig_res.FormatDescription();
  ASSERT_OK(deconfig_res.value());

  dut().RunInDriverContext([](UsbPeripheral& peripheral) {
    auto hierarchy = usb_inspect::ReadHierarchyFromInspector(peripheral.inspector());

    auto* periph_state = hierarchy.GetByPath({"usb-peripheral", "peripheral_state"});
    ASSERT_THAT(periph_state, ::testing::NotNull());
    EXPECT_THAT(
        *periph_state,
        NodeMatches(PropertyList(
            AllOf(Contains(BoolIs("unconfiguring_functions", false)),
                  Contains(BoolIs("enumerating", false)), Contains(UintIs("host_connect_count", 1)),
                  Contains(UintIs("host_disconnect_count", 1)),
                  Contains(UintIs("unconfigure_all_count", 2)),
                  Contains(UintIs("unconfigure_all_error_count", 1)),
                  Contains(IntIs("last_unconfigure_all_duration_ns", ::testing::Ge(0))),
                  Contains(IntIs("max_unconfigure_all_duration_ns", ::testing::Ge(0))),
                  Contains(StringIs("device_state", "kWaitForFunctionBind"))))));

    auto* func_node = hierarchy.GetByPath({"usb-peripheral", "functions", "function-000"});
    ASSERT_THAT(func_node, ::testing::NotNull());
    EXPECT_THAT(
        *func_node,
        NodeMatches(PropertyList(AllOf(
            Contains(BoolIs("registered", false)), Contains(BoolIs("configured", false)),
            Contains(BoolIs("unconfigure_in_flight", false)), Contains(UintIs("num_interfaces", 0)),
            Contains(IntIs("last_unconfigure_duration_ns", ::testing::Ge(0))),
            Contains(UintIs("unconfigure_error_count", 1))))));

    auto* dci_node = hierarchy.GetByPath({"usb-peripheral", "dci_metrics"});
    ASSERT_THAT(dci_node, ::testing::NotNull());
    EXPECT_THAT(*dci_node,
                NodeMatches(PropertyList(AllOf(
                    Contains(BoolIs("connected", false)), Contains(StringIs("speed", "undefined")),
                    Contains(UintIs("connect_count", 1)), Contains(UintIs("disconnect_count", 1)),
                    Contains(UintIs("set_configuration_count", 1))))));
  });
}

class UsbPeripheralDualFunctionTest : public UsbPeripheralFunctionTest {
 public:
  usb_peripheral_config::Config GetDriverConfig() override {
    usb_peripheral_config::Config config;
    config.functions() = {"test", "cdc"};
    return config;
  }
};

TEST_F(UsbPeripheralDualFunctionTest, ControlRequestsBeforeConfigVsDuringTeardown) {
  zx::result fn0_client_res = ConnectFunction("function-000");
  ASSERT_OK(fn0_client_res);
  fidl::WireSyncClient<ffunction::UsbFunction> fn0_client = std::move(fn0_client_res.value());

  zx::result fn1_client_res = ConnectFunction("function-001");
  ASSERT_OK(fn1_client_res);
  fidl::WireSyncClient<ffunction::UsbFunction> fn1_client = std::move(fn1_client_res.value());

  zx::result fake0_res = BindFakeFunction();
  ASSERT_OK(fake0_res);
  auto [fake0, fake0_ep] = std::move(fake0_res.value());

  zx::result fake1_res = BindFakeFunction();
  ASSERT_OK(fake1_res);
  auto [fake1, fake1_ep] = std::move(fake1_res.value());

  std::mutex completer_lock;
  std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> held_unconfigure;
  fake0->set_on_set_configured_async(
      [&](bool configured, FakeUsbFunction::SetConfiguredCompleterAsync completer) {
        if (!configured) {
          std::lock_guard lock(completer_lock);
          held_unconfigure = std::move(completer);
        } else {
          completer.ReplySuccess();
        }
      });

  fidl::Arena arena;
  auto ep0_res = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
  auto ep0_ch = fidl::Endpoints<fendpoint::Endpoint>::Create();
  ep0_res[0].direction = fdescriptor::wire::EndpointDirection::kIn;
  ep0_res[0].ep_info = BulkEpInfo(arena);
  ep0_res[0].max_packet_size = 512;
  ep0_res[0].endpoint = std::move(ep0_ch.server);

  auto alloc0 = fn0_client->AllocResources(1, ep0_res, {});
  ASSERT_TRUE(alloc0.ok());
  ASSERT_OK(alloc0.value());
  uint8_t intf0 = alloc0->value()->interface_nums[0];
  uint8_t ep_addr = alloc0->value()->endpoint_addrs[0];

  auto alloc1 = fn1_client->AllocResources(1, {}, {});
  ASSERT_TRUE(alloc1.ok());
  ASSERT_OK(alloc1.value());
  uint8_t intf1 = alloc1->value()->interface_nums[0];

  usb_interface_info_descriptor_t desc0 = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = intf0,
      .b_alternate_setting = 0,
      .b_num_endpoints = 1,
      .b_interface_class = 2,
      .b_interface_sub_class = 6,
      .b_interface_protocol = 0,
      .i_interface = 0,
  };
  std::vector<uint8_t> desc0_bytes(sizeof(desc0));
  memcpy(desc0_bytes.data(), &desc0, sizeof(desc0));
  ASSERT_OK(fn0_client
                ->Configure(
                    fidl::VectorView<uint8_t>::FromExternal(desc0_bytes.data(), desc0_bytes.size()),
                    std::move(fake0_ep))
                .value());

  usb_interface_info_descriptor_t desc1 = desc0;
  desc1.b_interface_number = intf1;
  desc1.b_num_endpoints = 0;
  std::vector<uint8_t> desc1_bytes(sizeof(desc1));
  memcpy(desc1_bytes.data(), &desc1, sizeof(desc1));
  ASSERT_OK(fn1_client
                ->Configure(
                    fidl::VectorView<uint8_t>::FromExternal(desc1_bytes.data(), desc1_bytes.size()),
                    std::move(fake1_ep))
                .value());

  ExpectControllerStarted(true);
  ASSERT_OK(dci()->SetConnected(true).status());
  std::vector<uint8_t> unused;

  // 1. Before SET_CONFIGURATION (state_ == kHostConnected, configuration_ == 0, not tearing down):
  // Non-standard Device-recipient and Interface class control requests are genuine protocol
  // violations -> return ZX_ERR_BAD_STATE.
  fdescriptor::wire::UsbSetup dev_setup = {
      .bm_request_type = fdescriptor::EndpointDirection::kOut |
                         fdescriptor::RequestRecipient::kDevice | fdescriptor::RequestType::kVendor,
      .b_request = 0x01,
      .w_value = 0,
      .w_index = 0,
      .w_length = 0,
  };
  auto pre_cfg_dev_res =
      dci().buffer(arena)->Control(dev_setup, fidl::VectorView<uint8_t>::FromExternal(unused));
  ASSERT_TRUE(pre_cfg_dev_res.ok());
  ASSERT_TRUE(pre_cfg_dev_res->is_error());
  EXPECT_STATUS(pre_cfg_dev_res->error_value(), ZX_ERR_BAD_STATE);

  fdescriptor::wire::UsbSetup intf_setup = {
      .bm_request_type = fdescriptor::EndpointDirection::kOut |
                         fdescriptor::RequestRecipient::kInterface |
                         fdescriptor::RequestType::kClass,
      .b_request = 0x43,
      .w_value = 0x000e,
      .w_index = intf0,
      .w_length = 0,
  };
  auto pre_cfg_res =
      dci().buffer(arena)->Control(intf_setup, fidl::VectorView<uint8_t>::FromExternal(unused));
  ASSERT_TRUE(pre_cfg_res.ok());
  ASSERT_TRUE(pre_cfg_res->is_error());
  EXPECT_STATUS(pre_cfg_res->error_value(), ZX_ERR_BAD_STATE);

  // 2. Configure the peripheral (SET_CONFIGURATION(1)).
  fdescriptor::wire::UsbSetup set_cfg = {
      .bm_request_type = fdescriptor::EndpointDirection::kOut |
                         fdescriptor::RequestRecipient::kDevice |
                         fdescriptor::RequestType::kStandard,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 0,
  };
  ASSERT_OK(dci()
                .buffer(arena)
                ->Control(set_cfg, fidl::VectorView<uint8_t>::FromExternal(unused))
                .value());

  // 3. Trigger Deconfigure() on fn1 while holding fn0's SetConfigured(false) completer open so
  // UsbPeripheral sits inside the async kUnregisteringFunction drain window before
  // StopController().
  auto cleanup = fit::defer([&]() {
    fake0->set_on_set_configured_async(nullptr);
    std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> to_reply;
    {
      std::lock_guard lock(completer_lock);
      to_reply = std::move(held_unconfigure);
      held_unconfigure.reset();
    }
    if (to_reply.has_value()) {
      to_reply->ReplySuccess();
    }
  });

  fidl::WireSharedClient<ffunction::UsbFunction> fn1_async(
      fn1_client.TakeClientEnd(), fdf::Dispatcher::GetCurrent()->async_dispatcher());
  bool deconfigure_completed = false;
  fn1_async->Deconfigure().ThenExactlyOnce([&](auto& res) {
    ASSERT_TRUE(res.ok());
    ASSERT_OK(res.value());
    deconfigure_completed = true;
  });

  dut().runtime().RunUntil([&]() {
    std::lock_guard lock(completer_lock);
    return held_unconfigure.has_value();
  });
  WaitUntilState(UsbPeripheral::DeviceState::kUnregisteringFunction);

  // Device, Interface, SetInterface, and Endpoint requests arriving during teardown must return
  // ZX_ERR_NOT_SUPPORTED (stalling EP0 cleanly without logging false ERROR diagnostics).
  auto teardown_dev_res =
      dci().buffer(arena)->Control(dev_setup, fidl::VectorView<uint8_t>::FromExternal(unused));
  ASSERT_TRUE(teardown_dev_res.ok());
  ASSERT_TRUE(teardown_dev_res->is_error());
  EXPECT_STATUS(teardown_dev_res->error_value(), ZX_ERR_NOT_SUPPORTED);

  auto teardown_intf_res =
      dci().buffer(arena)->Control(intf_setup, fidl::VectorView<uint8_t>::FromExternal(unused));
  ASSERT_TRUE(teardown_intf_res.ok());
  ASSERT_TRUE(teardown_intf_res->is_error());
  EXPECT_STATUS(teardown_intf_res->error_value(), ZX_ERR_NOT_SUPPORTED);

  fdescriptor::wire::UsbSetup set_intf = {
      .bm_request_type = fdescriptor::EndpointDirection::kOut |
                         fdescriptor::RequestRecipient::kInterface |
                         fdescriptor::RequestType::kStandard,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface),
      .w_value = 0,
      .w_index = intf0,
      .w_length = 0,
  };
  auto teardown_set_intf_res =
      dci().buffer(arena)->Control(set_intf, fidl::VectorView<uint8_t>::FromExternal(unused));
  ASSERT_TRUE(teardown_set_intf_res.ok());
  ASSERT_TRUE(teardown_set_intf_res->is_error());
  EXPECT_STATUS(teardown_set_intf_res->error_value(), ZX_ERR_NOT_SUPPORTED);

  fdescriptor::wire::UsbSetup ep_setup = {
      .bm_request_type = fdescriptor::EndpointDirection::kIn |
                         fdescriptor::RequestRecipient::kEndpoint |
                         fdescriptor::RequestType::kStandard,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus),
      .w_value = 0,
      .w_index = ep_addr,
      .w_length = 2,
  };
  auto teardown_ep_res =
      dci().buffer(arena)->Control(ep_setup, fidl::VectorView<uint8_t>::FromExternal(unused));
  ASSERT_TRUE(teardown_ep_res.ok());
  ASSERT_TRUE(teardown_ep_res->is_error());
  EXPECT_STATUS(teardown_ep_res->error_value(), ZX_ERR_NOT_SUPPORTED);

  cleanup.call();
  dut().runtime().RunUntil([&]() { return deconfigure_completed; });
  ExpectState(UsbPeripheral::DeviceState::kWaitForFunctionBind);
}

TEST_F(UsbPeripheralFunctionTest, DisconnectEndpointFailsIfEpNotAllocated) {
  ExpectControllerStarted(false);

  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::WireResult disconnect_res = function_client->DisconnectEndpoint(1);
  ASSERT_TRUE(disconnect_res.ok()) << disconnect_res.FormatDescription();
  EXPECT_STATUS(disconnect_res.value(), ZX_ERR_NOT_FOUND);
}

TEST_F(UsbPeripheralFunctionTest, DisconnectEndpointForwardsToDciAndIsIdempotent) {
  ExpectControllerStarted(false);

  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  zx::result<uint8_t> ep_addr_result = ConfigureDefaultFunction(function_client, arena);
  ASSERT_OK(ep_addr_result);
  uint8_t ep_addr = ep_addr_result.value();

  auto ep_endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
  fidl::WireResult connect_res =
      function_client->ConnectToEndpoint(ep_addr, std::move(ep_endpoints.server));
  ASSERT_TRUE(connect_res.ok()) << connect_res.FormatDescription();
  ASSERT_OK(connect_res.value());

  // Addresses with reserved bits (4..6) set must not alias allocated endpoints.
  {
    fidl::WireResult reserved_res =
        function_client->DisconnectEndpoint(static_cast<uint8_t>(ep_addr | 0x10u));
    ASSERT_TRUE(reserved_res.ok()) << reserved_res.FormatDescription();
    EXPECT_STATUS(reserved_res.value(), ZX_ERR_NOT_FOUND);
  }

  fidl::WireResult disconnect_res = function_client->DisconnectEndpoint(ep_addr);
  ASSERT_TRUE(disconnect_res.ok()) << disconnect_res.FormatDescription();
  ASSERT_OK(disconnect_res.value());

  dut().RunInEnvironmentTypeContext([ep_addr](UsbPeripheralTestEnvironment& env) {
    auto disconnected = env.dci().disconnected_endpoints();
    ASSERT_EQ(disconnected.size(), 1u);
    EXPECT_EQ(disconnected[0], ep_addr);
    EXPECT_FALSE(env.dci().has_endpoint(ep_addr));
  });

  zx_signals_t observed = 0;
  EXPECT_OK(ep_endpoints.client.channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(),
                                                   &observed));
  EXPECT_TRUE(observed & ZX_CHANNEL_PEER_CLOSED);

  // Calling DisconnectEndpoint again when unbound is idempotent.
  fidl::WireResult second_res = function_client->DisconnectEndpoint(ep_addr);
  ASSERT_TRUE(second_res.ok()) << second_res.FormatDescription();
  ASSERT_OK(second_res.value());
}

TEST_F(UsbPeripheralFunctionTest, DisconnectEndpointPropagatesDciNotSupported) {
  ExpectControllerStarted(false);

  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  zx::result<uint8_t> ep_addr_result = ConfigureDefaultFunction(function_client, arena);
  ASSERT_OK(ep_addr_result);
  uint8_t ep_addr = ep_addr_result.value();

  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    env.dci().set_fail_disconnect_status(ZX_ERR_NOT_SUPPORTED);
  });

  fidl::WireResult disconnect_res = function_client->DisconnectEndpoint(ep_addr);
  ASSERT_TRUE(disconnect_res.ok()) << disconnect_res.FormatDescription();
  EXPECT_STATUS(disconnect_res.value(), ZX_ERR_NOT_SUPPORTED);
}

TEST_F(UsbPeripheralFunctionTest, AllocResourcesOmitsEndpointAndConnectsLater) {
  ExpectControllerStarted(false);

  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  auto endpoints = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
  endpoints[0].direction = fdescriptor::wire::EndpointDirection::kOut;
  endpoints[0].ep_info = BulkEpInfo(arena);
  endpoints[0].max_packet_size = 512;
  // Leave endpoints[0].endpoint unset (invalid handle) to defer channel binding.

  fidl::WireResult alloc_res =
      function_client->AllocResources(1, endpoints, fidl::VectorView<fidl::StringView>());
  ASSERT_TRUE(alloc_res.ok()) << alloc_res.FormatDescription();
  ASSERT_TRUE(alloc_res->is_ok());
  ASSERT_EQ(alloc_res->value()->endpoint_addrs.size(), 1u);
  const uint8_t ep_addr = alloc_res->value()->endpoint_addrs[0];

  dut().RunInEnvironmentTypeContext([ep_addr](UsbPeripheralTestEnvironment& env) {
    EXPECT_FALSE(env.dci().has_endpoint(ep_addr));
  });

  // Bind the endpoint channel later via ConnectToEndpoint.
  auto ep_endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
  fidl::WireResult connect_res =
      function_client->ConnectToEndpoint(ep_addr, std::move(ep_endpoints.server));
  ASSERT_TRUE(connect_res.ok()) << connect_res.FormatDescription();
  ASSERT_OK(connect_res.value());

  dut().RunInEnvironmentTypeContext([ep_addr](UsbPeripheralTestEnvironment& env) {
    EXPECT_TRUE(env.dci().has_endpoint(ep_addr));
  });
}

TEST_F(UsbPeripheralFunctionTest, FunctionInitiatedEndpointStallTrackedInGetStatus) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  zx::result<uint8_t> configure_result = ConfigureDefaultFunction(function_client, arena);
  ASSERT_OK(configure_result);
  uint8_t ep_addr = configure_result.value();

  ExpectControllerStarted(true);
  ASSERT_OK(dci()->SetConnected(true).status());

  fdescriptor::wire::UsbSetup set_cfg = {
      .bm_request_type = fdescriptor::EndpointDirection::kOut |
                         fdescriptor::RequestRecipient::kDevice |
                         fdescriptor::RequestType::kStandard,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 0,
  };
  ASSERT_OK(dci().buffer(arena)->Control(set_cfg, fidl::VectorView<uint8_t>()).value());

  // Function-initiated EndpointSetStall should report halted (bit 0 = 1) in GET_STATUS(Endpoint).
  auto stall_res = function_client->EndpointSetStall(ep_addr);
  ASSERT_TRUE(stall_res.ok()) << stall_res.FormatDescription();
  ASSERT_OK(stall_res.value());
  ASSERT_NO_FATAL_FAILURE(ExpectEndpointHalted(ep_addr, true, "after EndpointSetStall"));

  // Function-initiated EndpointClearStall should clear the halted bit in GET_STATUS(Endpoint).
  auto clear_res = function_client->EndpointClearStall(ep_addr);
  ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();
  ASSERT_OK(clear_res.value());
  ASSERT_NO_FATAL_FAILURE(ExpectEndpointHalted(ep_addr, false, "after EndpointClearStall"));

  // Function-initiated EndpointSetStall followed by host CLEAR_FEATURE(ENDPOINT_HALT) should clear
  // the halted bit in GET_STATUS(Endpoint).
  auto stall_res2 = function_client->EndpointSetStall(ep_addr);
  ASSERT_TRUE(stall_res2.ok()) << stall_res2.FormatDescription();
  ASSERT_OK(stall_res2.value());

  fdescriptor::wire::UsbSetup clear_halt = {
      .bm_request_type = fdescriptor::EndpointDirection::kOut |
                         fdescriptor::RequestRecipient::kEndpoint |
                         fdescriptor::RequestType::kStandard,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature),
      .w_value = fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt),
      .w_index = ep_addr,
      .w_length = 0,
  };
  auto clear_halt_res = dci().buffer(arena)->Control(clear_halt, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(clear_halt_res.ok()) << clear_halt_res.FormatDescription();
  ASSERT_OK(clear_halt_res.value());
  ASSERT_NO_FATAL_FAILURE(ExpectEndpointHalted(ep_addr, false, "after host CLEAR_FEATURE"));

  // Disabling a stalled endpoint should also clear its cached stall state.
  auto stall_res3 = function_client->EndpointSetStall(ep_addr);
  ASSERT_TRUE(stall_res3.ok()) << stall_res3.FormatDescription();
  ASSERT_OK(stall_res3.value());

  auto disable_res = function_client->DisableEndpoint(ep_addr);
  ASSERT_TRUE(disable_res.ok()) << disable_res.FormatDescription();
  ASSERT_OK(disable_res.value());
  ASSERT_NO_FATAL_FAILURE(ExpectEndpointHalted(ep_addr, false, "after DisableEndpoint"));
}

TEST_F(UsbPeripheralFunctionTest, EndpointStallTrackingPreservesHardwareStateOnDciErrors) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  zx::result<uint8_t> configure_result = ConfigureDefaultFunction(function_client, arena);
  ASSERT_OK(configure_result);
  uint8_t ep_addr = configure_result.value();

  ExpectControllerStarted(true);
  ASSERT_OK(dci()->SetConnected(true).status());

  fdescriptor::wire::UsbSetup set_cfg = {
      .bm_request_type = fdescriptor::EndpointDirection::kOut |
                         fdescriptor::RequestRecipient::kDevice |
                         fdescriptor::RequestType::kStandard,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 0,
  };
  ASSERT_OK(dci().buffer(arena)->Control(set_cfg, fidl::VectorView<uint8_t>()).value());

  fdescriptor::wire::UsbSetup set_halt = {
      .bm_request_type = fdescriptor::EndpointDirection::kOut |
                         fdescriptor::RequestRecipient::kEndpoint |
                         fdescriptor::RequestType::kStandard,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetFeature),
      .w_value = fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt),
      .w_index = ep_addr,
      .w_length = 0,
  };
  fdescriptor::wire::UsbSetup clear_halt = {
      .bm_request_type = fdescriptor::EndpointDirection::kOut |
                         fdescriptor::RequestRecipient::kEndpoint |
                         fdescriptor::RequestType::kStandard,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature),
      .w_value = fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt),
      .w_index = ep_addr,
      .w_length = 0,
  };

  auto dci_cleanup = fit::defer([&]() {
    dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
      env.dci().fail_stall_.store(false);
      env.dci().fail_clear_stall_status_.store(ZX_OK);
      env.dci().fail_disable_status_.store(ZX_OK);
    });
  });

  // Failing EndpointSetStall and host SET_FEATURE(ENDPOINT_HALT) must not mark endpoint halted.
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().fail_stall_.store(true); });

  auto fn_stall_fail = function_client->EndpointSetStall(ep_addr);
  ASSERT_TRUE(fn_stall_fail.ok()) << fn_stall_fail.FormatDescription();
  ASSERT_NO_FATAL_FAILURE(ExpectEndpointHalted(ep_addr, false, "after failed EndpointSetStall"));

  auto host_stall_fail = dci().buffer(arena)->Control(set_halt, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(host_stall_fail.ok()) << host_stall_fail.FormatDescription();
  ASSERT_TRUE(host_stall_fail->is_error());
  EXPECT_STATUS(host_stall_fail->error_value(), ZX_ERR_IO_NOT_PRESENT);
  ASSERT_NO_FATAL_FAILURE(
      ExpectEndpointHalted(ep_addr, false, "after failed SET_FEATURE(ENDPOINT_HALT)"));

  // Stall succeeds once DCI recovers.
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().fail_stall_.store(false); });
  auto fn_stall_ok = function_client->EndpointSetStall(ep_addr);
  ASSERT_TRUE(fn_stall_ok.ok()) << fn_stall_ok.FormatDescription();
  ASSERT_OK(fn_stall_ok.value());
  ASSERT_NO_FATAL_FAILURE(ExpectEndpointHalted(ep_addr, true, "after successful EndpointSetStall"));

  // Failing EndpointClearStall and host CLEAR_FEATURE(ENDPOINT_HALT) must preserve halted state.
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().fail_stall_.store(true); });

  auto fn_clear_fail = function_client->EndpointClearStall(ep_addr);
  ASSERT_TRUE(fn_clear_fail.ok()) << fn_clear_fail.FormatDescription();
  ASSERT_NO_FATAL_FAILURE(ExpectEndpointHalted(ep_addr, true, "after failed EndpointClearStall"));

  auto host_clear_fail = dci().buffer(arena)->Control(clear_halt, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(host_clear_fail.ok()) << host_clear_fail.FormatDescription();
  ASSERT_TRUE(host_clear_fail->is_error());
  EXPECT_STATUS(host_clear_fail->error_value(), ZX_ERR_IO_NOT_PRESENT);
  ASSERT_NO_FATAL_FAILURE(
      ExpectEndpointHalted(ep_addr, true, "after failed CLEAR_FEATURE(ENDPOINT_HALT)"));

  // Genuine hardware/transport error (ZX_ERR_IO) on EndpointClearStall must also preserve halted
  // state and propagate the error to the host.
  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    env.dci().fail_stall_.store(false);
    env.dci().fail_clear_stall_status_.store(ZX_ERR_IO);
  });
  auto fn_clear_io_fail = function_client->EndpointClearStall(ep_addr);
  ASSERT_TRUE(fn_clear_io_fail.ok()) << fn_clear_io_fail.FormatDescription();
  ASSERT_NO_FATAL_FAILURE(
      ExpectEndpointHalted(ep_addr, true, "after ZX_ERR_IO EndpointClearStall"));

  auto host_clear_io_fail = dci().buffer(arena)->Control(clear_halt, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(host_clear_io_fail.ok()) << host_clear_io_fail.FormatDescription();
  ASSERT_TRUE(host_clear_io_fail->is_error());
  EXPECT_STATUS(host_clear_io_fail->error_value(), ZX_ERR_IO);
  ASSERT_NO_FATAL_FAILURE(
      ExpectEndpointHalted(ep_addr, true, "after ZX_ERR_IO CLEAR_FEATURE(ENDPOINT_HALT)"));

  // ZX_ERR_NOT_SUPPORTED (e.g., dwc2) on EndpointClearStall must clear tracked stall state and
  // succeed for both function-initiated EndpointClearStall and host CLEAR_FEATURE(ENDPOINT_HALT).
  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    env.dci().fail_clear_stall_status_.store(ZX_ERR_NOT_SUPPORTED);
  });
  auto fn_clear_not_supported = function_client->EndpointClearStall(ep_addr);
  ASSERT_TRUE(fn_clear_not_supported.ok()) << fn_clear_not_supported.FormatDescription();
  ASSERT_OK(fn_clear_not_supported.value());
  ASSERT_NO_FATAL_FAILURE(
      ExpectEndpointHalted(ep_addr, false, "after ZX_ERR_NOT_SUPPORTED EndpointClearStall"));

  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().fail_clear_stall_status_.store(ZX_OK); });
  ASSERT_OK(function_client->EndpointSetStall(ep_addr).value());
  ASSERT_NO_FATAL_FAILURE(ExpectEndpointHalted(ep_addr, true, "re-stalled before CLEAR_FEATURE"));

  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    env.dci().fail_clear_stall_status_.store(ZX_ERR_NOT_SUPPORTED);
  });
  auto host_clear_not_supported =
      dci().buffer(arena)->Control(clear_halt, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(host_clear_not_supported.ok()) << host_clear_not_supported.FormatDescription();
  ASSERT_OK(host_clear_not_supported.value());
  ASSERT_NO_FATAL_FAILURE(ExpectEndpointHalted(
      ep_addr, false, "after ZX_ERR_NOT_SUPPORTED CLEAR_FEATURE(ENDPOINT_HALT)"));

  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().fail_clear_stall_status_.store(ZX_OK); });
  ASSERT_OK(function_client->EndpointSetStall(ep_addr).value());
  ASSERT_NO_FATAL_FAILURE(ExpectEndpointHalted(ep_addr, true, "re-stalled before DisableEndpoint"));

  // Unexpected DisableEndpoint failure (ZX_ERR_INTERNAL) must preserve halted state, while
  // ZX_ERR_IO_NOT_PRESENT (unpowered/disconnected endpoint) clears halted state.
  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    env.dci().fail_disable_status_.store(ZX_ERR_INTERNAL);
  });
  auto disable_err = function_client->DisableEndpoint(ep_addr);
  ASSERT_TRUE(disable_err.ok()) << disable_err.FormatDescription();
  ASSERT_NO_FATAL_FAILURE(
      ExpectEndpointHalted(ep_addr, true, "after DisableEndpoint ZX_ERR_INTERNAL"));

  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    env.dci().fail_disable_status_.store(ZX_ERR_IO_NOT_PRESENT);
  });
  auto disable_not_present = function_client->DisableEndpoint(ep_addr);
  ASSERT_TRUE(disable_not_present.ok()) << disable_not_present.FormatDescription();
  ASSERT_NO_FATAL_FAILURE(
      ExpectEndpointHalted(ep_addr, false, "after DisableEndpoint ZX_ERR_IO_NOT_PRESENT"));
}

TEST_F(UsbPeripheralFunctionTest, FunctionInitiatedEndpointStallClearedAcrossLifecycle) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  std::shared_ptr<FakeUsbFunction> fake_function;
  zx::result<uint8_t> configure_result =
      ConfigureDefaultFunction(function_client, arena, &fake_function);
  ASSERT_OK(configure_result);
  uint8_t ep_addr = configure_result.value();
  uint8_t interface_num = 0;
  dut().RunInDriverContext([&](UsbPeripheral& peripheral) {
    auto allocs = peripheral.GetResourceAllocations(0);
    ASSERT_FALSE(allocs.interface_nums.empty());
    interface_num = allocs.interface_nums[0];
  });

  const std::string clear_event = std::format("endpoint 0x{:02x} stall cleared", ep_addr);

  ExpectControllerStarted(true);
  ASSERT_OK(dci()->SetConnected(true).status());

  auto make_set_cfg = [](uint16_t cfg_val) -> fdescriptor::wire::UsbSetup {
    return {
        .bm_request_type = fdescriptor::EndpointDirection::kOut |
                           fdescriptor::RequestRecipient::kDevice |
                           fdescriptor::RequestType::kStandard,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
        .w_value = cfg_val,
        .w_index = 0,
        .w_length = 0,
    };
  };
  const fdescriptor::wire::UsbSetup set_cfg_0 = make_set_cfg(0);
  const fdescriptor::wire::UsbSetup set_cfg_1 = make_set_cfg(1);

  ASSERT_OK(dci().buffer(arena)->Control(set_cfg_1, fidl::VectorView<uint8_t>()).value());
  // Initial SET_CONFIGURATION(1) on an unstalled endpoint must not record a stall-cleared event.
  EXPECT_EQ(CountDciInspectEvents(clear_event), 0u);

  // 1. SET_CONFIGURATION(0) clears function-initiated stall (recording one inspect event), and a
  // subsequent SET_CONFIGURATION(1) sees no residual tracked stall.
  ASSERT_OK(function_client->EndpointSetStall(ep_addr).value());
  ASSERT_NO_FATAL_FAILURE(
      ExpectEndpointHalted(ep_addr, true, "stalled before SET_CONFIGURATION(0)"));
  size_t clear_events = CountDciInspectEvents(clear_event);
  ASSERT_OK(dci().buffer(arena)->Control(set_cfg_0, fidl::VectorView<uint8_t>()).value());
  EXPECT_EQ(CountDciInspectEvents(clear_event), clear_events + 1);
  clear_events = CountDciInspectEvents(clear_event);
  ASSERT_OK(dci().buffer(arena)->Control(set_cfg_1, fidl::VectorView<uint8_t>()).value());
  EXPECT_EQ(CountDciInspectEvents(clear_event), clear_events);
  ASSERT_NO_FATAL_FAILURE(
      ExpectEndpointHalted(ep_addr, false, "cleared after SET_CONFIGURATION(0)"));

  // 2. Deconfigure()/Configure() clears stalled_eps_ inside FunctionUnregistered before the next
  // SET_CONFIGURATION(1) runs.
  ASSERT_OK(function_client->EndpointSetStall(ep_addr).value());
  ASSERT_NO_FATAL_FAILURE(ExpectEndpointHalted(ep_addr, true, "stalled before Deconfigure"));
  {
    fidl::WireResult deconfig_res = function_client->Deconfigure();
    ASSERT_TRUE(deconfig_res.ok()) << deconfig_res.FormatDescription();
    ASSERT_OK(deconfig_res.value());
  }
  fake_function->WaitUntilUnbound();
  ExpectState(UsbPeripheral::DeviceState::kWaitForFunctionBind);

  zx::result new_fake_res = BindFakeFunction();
  ASSERT_OK(new_fake_res);
  auto [new_fake, new_fake_ep] = std::move(new_fake_res.value());
  fake_function = std::move(new_fake);

  usb_interface_info_descriptor_t intf_desc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = interface_num,
      .b_alternate_setting = 0,
      .b_num_endpoints = 1,
      .b_interface_class = 8,
      .b_interface_sub_class = 6,
      .b_interface_protocol = 80,
  };
  usb_endpoint_info_descriptor_t ep_desc = {
      .b_length = sizeof(usb_endpoint_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = ep_addr,
      .bm_attributes = static_cast<uint8_t>(fdescriptor::EndpointType::kBulk),
      .w_max_packet_size = 512,
  };
  std::vector<uint8_t> descriptors(sizeof(intf_desc) + sizeof(ep_desc));
  memcpy(descriptors.data(), &intf_desc, sizeof(intf_desc));
  memcpy(descriptors.data() + sizeof(intf_desc), &ep_desc, sizeof(ep_desc));
  ASSERT_OK(function_client
                ->Configure(
                    fidl::VectorView<uint8_t>::FromExternal(descriptors.data(), descriptors.size()),
                    std::move(new_fake_ep))
                .value());
  ExpectControllerStarted(true);
  ASSERT_OK(dci()->SetConnected(true).status());
  clear_events = CountDciInspectEvents(clear_event);
  ASSERT_OK(dci().buffer(arena)->Control(set_cfg_1, fidl::VectorView<uint8_t>()).value());
  EXPECT_EQ(CountDciInspectEvents(clear_event), clear_events);
  ASSERT_NO_FATAL_FAILURE(ExpectEndpointHalted(ep_addr, false, "cleared after Deconfigure"));

  // 3. Host disconnect (SetConnected(false)) clears stalled_eps_ in OnDisconnectUnconfigureComplete
  // before reconnect and SET_CONFIGURATION(1).
  ASSERT_OK(function_client->EndpointSetStall(ep_addr).value());
  ASSERT_NO_FATAL_FAILURE(ExpectEndpointHalted(ep_addr, true, "stalled before disconnect"));
  ASSERT_OK(dci()->SetConnected(false).status());
  ASSERT_OK(dci()->SetConnected(true).status());
  clear_events = CountDciInspectEvents(clear_event);
  ASSERT_OK(dci().buffer(arena)->Control(set_cfg_1, fidl::VectorView<uint8_t>()).value());
  EXPECT_EQ(CountDciInspectEvents(clear_event), clear_events);
  ASSERT_NO_FATAL_FAILURE(
      ExpectEndpointHalted(ep_addr, false, "cleared after disconnect and reconnect"));

  // 4. Bus reset / fast reconnect and EndpointSetStall while unconfiguring_functions_ is held must
  // leave stalled_eps_ empty when teardown finishes.
  ASSERT_OK(function_client->EndpointSetStall(ep_addr).value());
  ASSERT_NO_FATAL_FAILURE(
      ExpectEndpointHalted(ep_addr, true, "stalled before fast-reconnect bus reset"));

  std::mutex completer_lock;
  bool cleaning_up = false;
  std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> held_unconfigure;
  libsync::Completion unconfigure_started;
  libsync::Completion disconnect_done;
  libsync::Completion reconnect_done;
  bool disconnect_sent = false;
  bool reconnect_sent = false;

  fdf::UnownedSynchronizedDispatcher bg_dispatcher = dut().runtime().StartBackgroundDispatcher();
  fidl::WireSharedClient<fdci::UsbDciInterface> async_dci(dci().TakeClientEnd(),
                                                          bg_dispatcher->async_dispatcher());

  auto unconfigure_cleanup = fit::defer([&]() {
    fake_function->set_on_set_configured_async(nullptr);
    std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> to_reply;
    {
      std::lock_guard lock(completer_lock);
      cleaning_up = true;
      to_reply = std::move(held_unconfigure);
      held_unconfigure.reset();
    }
    if (to_reply.has_value()) {
      to_reply->ReplySuccess();
    }
    if (disconnect_sent) {
      disconnect_done.Wait();
    }
    if (reconnect_sent) {
      reconnect_done.Wait();
    }
  });

  fake_function->set_on_set_configured_async(
      [&](bool configured, FakeUsbFunction::SetConfiguredCompleterAsync completer) {
        if (!configured) {
          std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> immediate_reply;
          {
            std::lock_guard lock(completer_lock);
            if (cleaning_up) {
              immediate_reply = std::move(completer);
            } else {
              held_unconfigure = std::move(completer);
              unconfigure_started.Signal();
            }
          }
          if (immediate_reply.has_value()) {
            immediate_reply->ReplySuccess();
          }
        } else {
          completer.ReplySuccess();
        }
      });

  disconnect_sent = true;
  async_dci->SetConnected(false).ThenExactlyOnce(
      [&](fidl::WireUnownedResult<fdci::UsbDciInterface::SetConnected>& res) {
        EXPECT_TRUE(res.ok()) << res.FormatDescription();
        disconnect_done.Signal();
      });

  unconfigure_started.Wait();

  // Function EndpointSetStall while unconfiguring_functions_ is true must succeed without
  // re-inserting into stalled_eps_.
  size_t stalls_before_unconfig = 0;
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    stalls_before_unconfig = env.dci().set_stalls().size();
  });
  {
    auto mid_unconfig_stall = function_client->EndpointSetStall(ep_addr);
    ASSERT_TRUE(mid_unconfig_stall.ok()) << mid_unconfig_stall.FormatDescription();
    ASSERT_OK(mid_unconfig_stall.value());
  }
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    EXPECT_EQ(env.dci().set_stalls().size(), stalls_before_unconfig + 1);
  });

  reconnect_sent = true;
  async_dci->SetConnected(true).ThenExactlyOnce(
      [&](fidl::WireUnownedResult<fdci::UsbDciInterface::SetConnected>& res) {
        EXPECT_TRUE(res.ok()) << res.FormatDescription();
        reconnect_done.Signal();
      });
  reconnect_done.Wait();

  {
    std::lock_guard lock(completer_lock);
    EXPECT_TRUE(held_unconfigure.has_value());
  }
  unconfigure_cleanup.call();

  auto async_set_cfg = [&](uint16_t cfg_val) {
    libsync::Completion done;
    async_dci.buffer(arena)
        ->Control(make_set_cfg(cfg_val), fidl::VectorView<uint8_t>())
        .ThenExactlyOnce([&](fidl::WireUnownedResult<fdci::UsbDciInterface::Control>& res) {
          auto signal = fit::defer([&] { done.Signal(); });
          EXPECT_TRUE(res.ok()) << res.FormatDescription();
          if (res.ok()) {
            EXPECT_OK(res.value());
          }
        });
    done.Wait();
  };
  auto async_expect_ep_halted = [&](uint8_t target_ep, bool expected_halted,
                                    std::string_view step) {
    SCOPED_TRACE(step);
    fdescriptor::wire::UsbSetup get_status = {
        .bm_request_type = fdescriptor::EndpointDirection::kIn |
                           fdescriptor::RequestRecipient::kEndpoint |
                           fdescriptor::RequestType::kStandard,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus),
        .w_value = 0,
        .w_index = target_ep,
        .w_length = 2,
    };
    libsync::Completion done;
    async_dci.buffer(arena)
        ->Control(get_status, fidl::VectorView<uint8_t>())
        .ThenExactlyOnce([&](fidl::WireUnownedResult<fdci::UsbDciInterface::Control>& res) {
          auto signal = fit::defer([&] { done.Signal(); });
          EXPECT_TRUE(res.ok()) << res.FormatDescription();
          if (res.ok() && res->is_ok()) {
            ASSERT_EQ(res->value()->read.size(), 2u);
            EXPECT_EQ(res->value()->read[0], expected_halted ? 0x01u : 0x00u);
            EXPECT_EQ(res->value()->read[1], 0x00u);
          } else {
            ADD_FAILURE() << "GET_STATUS failed";
          }
        });
    done.Wait();
  };

  clear_events = CountDciInspectEvents(clear_event);
  async_set_cfg(1);
  EXPECT_EQ(CountDciInspectEvents(clear_event), clear_events);
  async_expect_ep_halted(ep_addr, false, "cleared after fast-reconnect bus reset");

  // 5. ClearFunctions clears stalled_eps_. Configure a different endpoint direction afterward and
  // verify SET_CONFIGURATION(1) does not issue DCI EndpointClearStall for the old stalled endpoint
  // (nor for the new unenabled endpoint).
  ASSERT_OK(function_client->EndpointSetStall(ep_addr).value());
  async_expect_ep_halted(ep_addr, true, "stalled before ClearFunctions");

  auto peripheral_client_res = ConnectPeripheral();
  ASSERT_OK(peripheral_client_res);
  auto peripheral_client = std::move(peripheral_client_res.value());
  ASSERT_TRUE(peripheral_client->ClearFunctions().ok());
  WaitUntilState(UsbPeripheral::DeviceState::kNoConfiguration);

  fperipheral::wire::DeviceDescriptor device_desc = {};
  device_desc.bcd_usb = 0x0200;
  device_desc.b_max_packet_size0 = 64;
  device_desc.id_vendor = 0x18D1;
  device_desc.id_product = 0xA4A2;
  device_desc.bcd_device = 0x0100;
  device_desc.manufacturer = "Google";
  device_desc.product = "Fuchsia";
  device_desc.serial = "123456";
  device_desc.b_num_configurations = 1;
  fperipheral::wire::FunctionDescriptor func_desc = {
      .interface_class = 0xFF,
      .interface_subclass = 0,
      .interface_protocol = 0,
  };
  fidl::VectorView<fperipheral::wire::FunctionDescriptor> func_list(arena, 1);
  func_list[0] = func_desc;
  fidl::VectorView<fidl::VectorView<fperipheral::wire::FunctionDescriptor>> configs(arena, 1);
  configs[0] = func_list;
  ASSERT_OK(peripheral_client->SetConfiguration(device_desc, configs).value());

  zx::result fn2_client_res = ConnectFunction();
  ASSERT_OK(fn2_client_res);
  fidl::WireSyncClient<ffunction::UsbFunction> fn2_client = std::move(fn2_client_res.value());
  zx::result<uint8_t> reconfig_ep = ConfigureDefaultFunction(
      fn2_client, arena, nullptr, fdescriptor::wire::EndpointDirection::kOut);
  ASSERT_OK(reconfig_ep);
  uint8_t ep_out = reconfig_ep.value();
  EXPECT_NE(ep_out, ep_addr);

  size_t clear_stalls_before = 0;
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    clear_stalls_before = env.dci().clear_stalls().size();
  });
  clear_events = CountDciInspectEvents(clear_event);

  {
    libsync::Completion re_conn_done;
    async_dci->SetConnected(true).ThenExactlyOnce(
        [&](fidl::WireUnownedResult<fdci::UsbDciInterface::SetConnected>& res) {
          EXPECT_TRUE(res.ok()) << res.FormatDescription();
          re_conn_done.Signal();
        });
    re_conn_done.Wait();
  }
  async_set_cfg(1);

  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    auto clear_stalls = env.dci().clear_stalls();
    ASSERT_GE(clear_stalls.size(), clear_stalls_before);
    auto begin = clear_stalls.begin() + static_cast<ptrdiff_t>(clear_stalls_before);
    EXPECT_EQ(std::find(begin, clear_stalls.end(), ep_out), clear_stalls.end());
    EXPECT_EQ(std::find(begin, clear_stalls.end(), ep_addr), clear_stalls.end());
  });
  EXPECT_EQ(CountDciInspectEvents(clear_event), clear_events);
  async_expect_ep_halted(ep_out, false, "new OUT endpoint starts unhalted");
}

TEST_F(UsbPeripheralFunctionTest, ConfigureRejectsEndpointAddressWithReservedBits) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  auto endpoints = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
  endpoints[0].direction = fdescriptor::wire::EndpointDirection::kIn;
  endpoints[0].ep_info = BulkEpInfo(arena);
  endpoints[0].max_packet_size = 512;
  auto ep_endpoints = fidl::Endpoints<fendpoint::Endpoint>::Create();
  endpoints[0].endpoint = std::move(ep_endpoints.server);

  fidl::WireResult alloc_res =
      function_client->AllocResources(1, endpoints, fidl::VectorView<fidl::StringView>());
  ASSERT_TRUE(alloc_res.ok()) << alloc_res.FormatDescription();
  ASSERT_OK(alloc_res.value());
  uint8_t interface_num = alloc_res->value()->interface_nums[0];
  uint8_t ep_addr = alloc_res->value()->endpoint_addrs[0];

  zx::result fake_res = BindFakeFunction();
  ASSERT_OK(fake_res);
  auto [fake_fn, fake_ep] = std::move(fake_res.value());

  usb_interface_info_descriptor_t intf_desc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = interface_num,
      .b_alternate_setting = 0,
      .b_num_endpoints = 1,
      .b_interface_class = 8,
      .b_interface_sub_class = 6,
      .b_interface_protocol = 80,
  };
  usb_endpoint_info_descriptor_t ep_desc = {
      .b_length = sizeof(usb_endpoint_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = static_cast<uint8_t>(ep_addr | 0x20u),
      .bm_attributes = static_cast<uint8_t>(fdescriptor::EndpointType::kBulk),
      .w_max_packet_size = 512,
  };
  std::vector<uint8_t> descriptors(sizeof(intf_desc) + sizeof(ep_desc));
  memcpy(descriptors.data(), &intf_desc, sizeof(intf_desc));
  memcpy(descriptors.data() + sizeof(intf_desc), &ep_desc, sizeof(ep_desc));

  fidl::WireResult cfg_res = function_client->Configure(
      fidl::VectorView<uint8_t>::FromExternal(descriptors.data(), descriptors.size()),
      std::move(fake_ep));
  ASSERT_TRUE(cfg_res.ok()) << cfg_res.FormatDescription();
  EXPECT_STATUS(cfg_res.value(), ZX_ERR_INVALID_ARGS);
}

TEST_F(UsbPeripheralDualFunctionTest, EndpointStallRejectsUnownedAndReservedAddresses) {
  zx::result fn0_client_res = ConnectFunction("function-000");
  ASSERT_OK(fn0_client_res);
  fidl::WireSyncClient<ffunction::UsbFunction> fn0_client = std::move(fn0_client_res.value());

  zx::result fn1_client_res = ConnectFunction("function-001");
  ASSERT_OK(fn1_client_res);
  fidl::WireSyncClient<ffunction::UsbFunction> fn1_client = std::move(fn1_client_res.value());

  fidl::Arena arena;
  zx::result<uint8_t> ep0_res = ConfigureDefaultFunction(fn0_client, arena);
  ASSERT_OK(ep0_res);
  uint8_t ep0 = ep0_res.value();

  zx::result<uint8_t> ep1_res = ConfigureDefaultFunction(fn1_client, arena);
  ASSERT_OK(ep1_res);
  uint8_t ep1 = ep1_res.value();

  ExpectControllerStarted(true);
  ASSERT_OK(dci()->SetConnected(true).status());

  fdescriptor::wire::UsbSetup set_cfg = {
      .bm_request_type = fdescriptor::EndpointDirection::kOut |
                         fdescriptor::RequestRecipient::kDevice |
                         fdescriptor::RequestType::kStandard,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 0,
  };
  ASSERT_OK(dci().buffer(arena)->Control(set_cfg, fidl::VectorView<uint8_t>()).value());

  // Cross-function isolation: Function 0 cannot stall, clear, or disable Function 1's endpoint.
  EXPECT_STATUS(fn0_client->EndpointSetStall(ep1).value(), ZX_ERR_NOT_FOUND);
  EXPECT_STATUS(fn0_client->EndpointClearStall(ep1).value(), ZX_ERR_NOT_FOUND);
  EXPECT_STATUS(fn0_client->DisableEndpoint(ep1).value(), ZX_ERR_NOT_FOUND);

  // Reserved bits (0x20) or EP0 (0x00, 0x80) must be rejected by function endpoint ops.
  for (uint8_t bad_ep : {static_cast<uint8_t>(ep0 | 0x20), uint8_t{0x00}, uint8_t{0x80}}) {
    EXPECT_STATUS(fn0_client->EndpointSetStall(bad_ep).value(), ZX_ERR_NOT_FOUND);
    EXPECT_STATUS(fn0_client->EndpointClearStall(bad_ep).value(), ZX_ERR_NOT_FOUND);
    EXPECT_STATUS(fn0_client->DisableEndpoint(bad_ep).value(), ZX_ERR_NOT_FOUND);
  }

  ASSERT_NO_FATAL_FAILURE(ExpectEndpointHalted(ep1, false, "function 1 endpoint unhalted"));
}

// Verifies that when AllocResources() is in flight on an async dynamic AllocEndpoint() call:
// 1. Concurrent Configure() and AllocResources() on the same function are rejected with
//    ZX_ERR_BAD_STATE.
// 2. If ClearFunctions() + SetConfiguration() advances config_generation_ and a new generation
//    allocates the same interface/endpoint/string indices, completing the stale AllocEndpoint()
//    frees only the orphaned stale endpoint and does NOT wipe or double-free the new generation's
//    live resources.
TEST_F(UnmanagedUsbPeripheralReadyTest,
       AllocResourcesDynamicCrossGenerationDoesNotCorruptNewGeneration) {
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().SetHardwareInfo({}, true); });

  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  WaitForChildNode("function-000");
  auto fn0_gen1_res = ConnectFunction("function-000");
  ASSERT_OK(fn0_gen1_res);
  fidl::WireSharedClient<ffunction::UsbFunction> fn0_gen1_async(
      fn0_gen1_res.value().TakeClientEnd(), fdf::Dispatcher::GetCurrent()->async_dispatcher());

  std::mutex alloc_lock;
  uint32_t alloc_calls = 0;
  std::optional<FakeDevice::AllocEndpointCompleterAsync> held_alloc;
  auto alloc_cleanup = fit::defer([&] {
    dut().RunInEnvironmentTypeContext(
        [](UsbPeripheralTestEnvironment& env) { env.dci().set_on_alloc_endpoint_async(nullptr); });
    std::optional<FakeDevice::AllocEndpointCompleterAsync> to_reply;
    {
      std::lock_guard lock(alloc_lock);
      to_reply = std::move(held_alloc);
      held_alloc.reset();
    }
    if (to_reply.has_value()) {
      to_reply->ReplyError(ZX_ERR_CANCELED);
    }
  });
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().set_on_alloc_endpoint_async([&](fdescriptor::wire::EndpointDirection,
                                              FakeDevice::AllocEndpointCompleterAsync completer) {
      std::lock_guard lock(alloc_lock);
      if (alloc_calls++ == 0) {
        completer.ReplySuccess(0x81);
        return;
      }
      held_alloc.emplace(std::move(completer));
    });
  });

  fidl::Arena arena;
  auto gen1_eps = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 2);
  auto gen1_ep0 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  auto gen1_ep1 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  gen1_eps[0].direction = fdescriptor::wire::EndpointDirection::kIn;
  gen1_eps[0].ep_info = BulkEpInfo(arena);
  gen1_eps[0].max_packet_size = 512;
  gen1_eps[0].endpoint = std::move(gen1_ep0.server);
  gen1_eps[1].direction = fdescriptor::wire::EndpointDirection::kIn;
  gen1_eps[1].ep_info = BulkEpInfo(arena);
  gen1_eps[1].max_packet_size = 512;
  gen1_eps[1].endpoint = std::move(gen1_ep1.server);
  auto gen1_strings = fidl::VectorView<fidl::StringView>(arena, 1);
  gen1_strings[0] = fidl::StringView(arena, "gen1_str");

  auto gen1_alloc_done = std::make_shared<bool>(false);
  fn0_gen1_async->AllocResources(1, gen1_eps, gen1_strings)
      .ThenExactlyOnce(
          [gen1_alloc_done](fidl::WireUnownedResult<ffunction::UsbFunction::AllocResources>& res) {
            if (res.ok()) {
              EXPECT_TRUE(res->is_error());
            }
            *gen1_alloc_done = true;
          });

  dut().runtime().RunUntil([&] {
    std::lock_guard lock(alloc_lock);
    return held_alloc.has_value();
  });
  EXPECT_FALSE(*gen1_alloc_done);

  // While AllocResources() is in flight, concurrent Configure() and AllocResources() must be
  // rejected with ZX_ERR_BAD_STATE.
  {
    auto iface_eps = fidl::CreateEndpoints<ffunction::UsbFunctionInterface>();
    ASSERT_OK(iface_eps);
    bool conf_done = false;
    zx_status_t conf_status = ZX_OK;
    fn0_gen1_async->Configure(fidl::VectorView<uint8_t>(), std::move(iface_eps->client))
        .ThenExactlyOnce([&](fidl::WireUnownedResult<ffunction::UsbFunction::Configure>& res) {
          ASSERT_TRUE(res.ok()) << res.FormatDescription();
          conf_status = res->is_ok() ? ZX_OK : res->error_value();
          conf_done = true;
        });
    dut().runtime().RunUntil([&] { return conf_done; });
    EXPECT_STATUS(conf_status, ZX_ERR_BAD_STATE);

    bool dup_alloc_done = false;
    zx_status_t dup_alloc_status = ZX_OK;
    fn0_gen1_async->AllocResources(1, {}, {}).ThenExactlyOnce(
        [&](fidl::WireUnownedResult<ffunction::UsbFunction::AllocResources>& res) {
          ASSERT_TRUE(res.ok()) << res.FormatDescription();
          dup_alloc_status = res->is_ok() ? ZX_OK : res->error_value();
          dup_alloc_done = true;
        });
    dut().runtime().RunUntil([&] { return dup_alloc_done; });
    EXPECT_STATUS(dup_alloc_status, ZX_ERR_BAD_STATE);
  }

  // Advance config_generation_ via ClearFunctions() + SetConfiguration() and allocate the same
  // interface (0), endpoint (0x81), and string slot (4) in the new generation.
  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    env.dci().set_on_alloc_endpoint_async(nullptr);
    env.dci().ResetDynamicEpAllocator();
  });

  auto periph_client = Client();
  auto clear_res = periph_client->ClearFunctions();
  ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();
  ExpectState(UsbPeripheral::DeviceState::kNoConfiguration);

  auto set_cfg_res = periph_client->SetConfiguration(CreateTestDeviceDescriptor(),
                                                     CreateTestFunctionDescriptors(arena));
  ASSERT_TRUE(set_cfg_res.ok()) << set_cfg_res.FormatDescription();
  ASSERT_TRUE(set_cfg_res->is_ok());
  WaitForChildNode("function-000");

  auto fn0_gen2_res = ConnectFunction("function-000");
  ASSERT_OK(fn0_gen2_res);
  fidl::WireSyncClient<ffunction::UsbFunction> fn0_gen2 = std::move(fn0_gen2_res.value());

  auto gen2_eps = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
  auto gen2_ep0 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  gen2_eps[0].direction = fdescriptor::wire::EndpointDirection::kIn;
  gen2_eps[0].ep_info = BulkEpInfo(arena);
  gen2_eps[0].max_packet_size = 512;
  gen2_eps[0].endpoint = std::move(gen2_ep0.server);
  auto gen2_strings = fidl::VectorView<fidl::StringView>(arena, 1);
  gen2_strings[0] = fidl::StringView(arena, "gen2_str");

  auto gen2_alloc_res = fn0_gen2->AllocResources(1, gen2_eps, gen2_strings);
  ASSERT_TRUE(gen2_alloc_res.ok()) << gen2_alloc_res.FormatDescription();
  ASSERT_TRUE(gen2_alloc_res->is_ok()) << zx_status_get_string(gen2_alloc_res->error_value());
  ASSERT_EQ(gen2_alloc_res->value()->interface_nums.size(), 1u);
  ASSERT_EQ(gen2_alloc_res->value()->endpoint_addrs.size(), 1u);
  ASSERT_EQ(gen2_alloc_res->value()->string_indices.size(), 1u);
  const uint8_t gen2_intf = gen2_alloc_res->value()->interface_nums[0];
  const uint8_t gen2_ep = gen2_alloc_res->value()->endpoint_addrs[0];
  const uint8_t gen2_str_idx = gen2_alloc_res->value()->string_indices[0];
  EXPECT_EQ(gen2_intf, 0u);
  EXPECT_EQ(gen2_ep, 0x81u);

  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().clear_freed_endpoints(); });

  // Complete the stale generation-1 AllocEndpoint() with 0x82. Only 0x82 should be freed; gen 2's
  // 0x81, interface 0, and string must remain intact.
  {
    std::optional<FakeDevice::AllocEndpointCompleterAsync> to_reply;
    {
      std::lock_guard lock(alloc_lock);
      to_reply = std::move(held_alloc);
      held_alloc.reset();
    }
    ASSERT_TRUE(to_reply.has_value());
    to_reply->ReplySuccess(0x82);
  }

  dut().runtime().RunUntil([&] {
    return dut().RunInEnvironmentTypeContext<bool>(
        [](UsbPeripheralTestEnvironment& env) { return !env.dci().freed_endpoints().empty(); });
  });
  dut().runtime().RunUntil([&] { return *gen1_alloc_done; });

  // Configure gen 2 (also acting as a FIFO barrier on the dci_ channel via StartController).
  auto bind_res = BindFakeFunction();
  ASSERT_OK(bind_res);
  auto [fake_gen2, fake_gen2_ep] = std::move(bind_res.value());
  usb_interface_info_descriptor_t intf_desc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = gen2_intf,
      .b_alternate_setting = 0,
      .b_num_endpoints = 1,
      .b_interface_class = 0xff,
      .b_interface_sub_class = 0,
      .b_interface_protocol = 0,
      .i_interface = gen2_str_idx,
  };
  usb_endpoint_info_descriptor_t ep_desc = {
      .b_length = sizeof(usb_endpoint_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = gen2_ep,
      .bm_attributes = static_cast<uint8_t>(fdescriptor::EndpointType::kBulk),
      .w_max_packet_size = 512,
  };
  std::vector<uint8_t> descriptors(sizeof(intf_desc) + sizeof(ep_desc));
  memcpy(descriptors.data(), &intf_desc, sizeof(intf_desc));
  memcpy(descriptors.data() + sizeof(intf_desc), &ep_desc, sizeof(ep_desc));
  auto gen2_conf_res = fn0_gen2->Configure(fidl::VectorView<uint8_t>::FromExternal(descriptors),
                                           std::move(fake_gen2_ep));
  ASSERT_TRUE(gen2_conf_res.ok()) << gen2_conf_res.FormatDescription();
  ASSERT_OK(gen2_conf_res.value());
  ExpectState(UsbPeripheral::DeviceState::kPeripheralReady);

  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    EXPECT_THAT(env.dci().freed_endpoints(), ::testing::ElementsAre(uint8_t{0x82}));
  });
  dut().RunInDriverContext([gen2_intf, gen2_ep, gen2_str_idx](UsbPeripheral& driver) {
    auto alloc = driver.GetResourceAllocations(0);
    EXPECT_THAT(alloc.interface_nums, ::testing::ElementsAre(gen2_intf));
    EXPECT_THAT(alloc.endpoint_addrs, ::testing::ElementsAre(gen2_ep));
    EXPECT_THAT(alloc.string_indices, ::testing::ElementsAre(gen2_str_idx));
  });

  fdescriptor::wire::UsbSetup get_str = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestIn,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
      .w_value = usb_descriptor_w_value(fdescriptor::DescriptorType::kString, gen2_str_idx),
      .w_index = 0,
      .w_length = 256,
  };
  auto str_res = dci().buffer(arena)->Control(get_str, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(str_res.ok()) << str_res.FormatDescription();
  ASSERT_TRUE(str_res->is_ok());
  std::string decoded;
  const auto& raw = str_res->value()->read;
  for (size_t i = 2; i + 1 < raw.size(); i += 2) {
    decoded.push_back(static_cast<char>(raw[i]));
  }
  EXPECT_EQ(decoded, "gen2_str");
}

// Verifies that holding dci_->ConnectToEndpoint() during AllocResources() rejects concurrent
// Configure() with ZX_ERR_BAD_STATE, and if ClearFunctions() + SetConfiguration() advances
// config_generation_, completing the stale ConnectToEndpoint() does not wipe or double-free the
// new generation's live resources.
TEST_F(UnmanagedUsbPeripheralReadyTest,
       AllocResourcesConnectToEndpointCrossGenerationDoesNotCorruptNewGeneration) {
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().SetHardwareInfo({}, true); });

  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  WaitForChildNode("function-000");
  auto fn0_gen1_res = ConnectFunction("function-000");
  ASSERT_OK(fn0_gen1_res);
  fidl::WireSharedClient<ffunction::UsbFunction> fn0_gen1_async(
      fn0_gen1_res.value().TakeClientEnd(), fdf::Dispatcher::GetCurrent()->async_dispatcher());

  std::mutex connect_lock;
  std::optional<FakeDevice::ConnectToEndpointCompleterAsync> held_connect;
  fidl::ServerEnd<fendpoint::Endpoint> held_ep_server;
  auto connect_cleanup = fit::defer([&] {
    dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
      env.dci().set_on_connect_to_endpoint_async(nullptr);
    });
    std::optional<FakeDevice::ConnectToEndpointCompleterAsync> to_reply;
    {
      std::lock_guard lock(connect_lock);
      to_reply = std::move(held_connect);
      held_connect.reset();
    }
    if (to_reply.has_value()) {
      to_reply->ReplyError(ZX_ERR_CANCELED);
    }
  });
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().set_on_connect_to_endpoint_async(
        [&](uint8_t, fidl::ServerEnd<fendpoint::Endpoint> ep,
            FakeDevice::ConnectToEndpointCompleterAsync completer) {
          std::lock_guard lock(connect_lock);
          held_ep_server = std::move(ep);
          held_connect.emplace(std::move(completer));
        });
  });

  fidl::Arena arena;
  auto gen1_eps = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
  auto gen1_ep0 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  gen1_eps[0].direction = fdescriptor::wire::EndpointDirection::kIn;
  gen1_eps[0].ep_info = BulkEpInfo(arena);
  gen1_eps[0].max_packet_size = 512;
  gen1_eps[0].endpoint = std::move(gen1_ep0.server);
  auto gen1_strings = fidl::VectorView<fidl::StringView>(arena, 1);
  gen1_strings[0] = fidl::StringView(arena, "gen1_connect_str");

  fn0_gen1_async->AllocResources(1, gen1_eps, gen1_strings)
      .ThenExactlyOnce([](fidl::WireUnownedResult<ffunction::UsbFunction::AllocResources>& res) {
        if (res.ok()) {
          EXPECT_TRUE(res->is_error());
        }
      });

  dut().runtime().RunUntil([&] {
    std::lock_guard lock(connect_lock);
    return held_connect.has_value();
  });

  // Concurrent Configure() while ConnectToEndpoint() is in flight must be rejected.
  {
    auto iface_eps = fidl::CreateEndpoints<ffunction::UsbFunctionInterface>();
    ASSERT_OK(iface_eps);
    bool conf_done = false;
    zx_status_t conf_status = ZX_OK;
    fn0_gen1_async->Configure(fidl::VectorView<uint8_t>(), std::move(iface_eps->client))
        .ThenExactlyOnce([&](fidl::WireUnownedResult<ffunction::UsbFunction::Configure>& res) {
          ASSERT_TRUE(res.ok()) << res.FormatDescription();
          conf_status = res->is_ok() ? ZX_OK : res->error_value();
          conf_done = true;
        });
    dut().runtime().RunUntil([&] { return conf_done; });
    EXPECT_STATUS(conf_status, ZX_ERR_BAD_STATE);
  }

  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    env.dci().set_on_connect_to_endpoint_async(nullptr);
    env.dci().ResetDynamicEpAllocator();
  });

  auto periph_client = Client();
  auto clear_res = periph_client->ClearFunctions();
  ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();
  ExpectState(UsbPeripheral::DeviceState::kNoConfiguration);

  auto set_cfg_res = periph_client->SetConfiguration(CreateTestDeviceDescriptor(),
                                                     CreateTestFunctionDescriptors(arena));
  ASSERT_TRUE(set_cfg_res.ok()) << set_cfg_res.FormatDescription();
  ASSERT_TRUE(set_cfg_res->is_ok());
  WaitForChildNode("function-000");

  auto fn0_gen2_res = ConnectFunction("function-000");
  ASSERT_OK(fn0_gen2_res);
  fidl::WireSyncClient<ffunction::UsbFunction> fn0_gen2 = std::move(fn0_gen2_res.value());

  auto gen2_eps = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
  auto gen2_ep0 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  gen2_eps[0].direction = fdescriptor::wire::EndpointDirection::kIn;
  gen2_eps[0].ep_info = BulkEpInfo(arena);
  gen2_eps[0].max_packet_size = 512;
  gen2_eps[0].endpoint = std::move(gen2_ep0.server);
  auto gen2_strings = fidl::VectorView<fidl::StringView>(arena, 1);
  gen2_strings[0] = fidl::StringView(arena, "gen2_connect_str");

  auto gen2_alloc_res = fn0_gen2->AllocResources(1, gen2_eps, gen2_strings);
  ASSERT_TRUE(gen2_alloc_res.ok()) << gen2_alloc_res.FormatDescription();
  ASSERT_TRUE(gen2_alloc_res->is_ok()) << zx_status_get_string(gen2_alloc_res->error_value());
  const uint8_t gen2_intf = gen2_alloc_res->value()->interface_nums[0];
  const uint8_t gen2_ep = gen2_alloc_res->value()->endpoint_addrs[0];
  const uint8_t gen2_str_idx = gen2_alloc_res->value()->string_indices[0];
  EXPECT_EQ(gen2_intf, 0u);
  EXPECT_EQ(gen2_ep, 0x81u);

  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().clear_freed_endpoints(); });

  // Complete stale gen-1 ConnectToEndpoint().
  {
    std::optional<FakeDevice::ConnectToEndpointCompleterAsync> to_reply;
    {
      std::lock_guard lock(connect_lock);
      to_reply = std::move(held_connect);
      held_connect.reset();
    }
    ASSERT_TRUE(to_reply.has_value());
    to_reply->ReplySuccess();
  }

  // Configure gen 2: StartController() on the same dci_ channel guarantees the earlier stale
  // ConnectToEndpoint() reply has been processed, and validates gen 2's allocations are intact.
  auto bind_res = BindFakeFunction();
  ASSERT_OK(bind_res);
  auto [fake_gen2, fake_gen2_ep] = std::move(bind_res.value());
  usb_interface_info_descriptor_t intf_desc = {
      .b_length = sizeof(usb_interface_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = gen2_intf,
      .b_alternate_setting = 0,
      .b_num_endpoints = 1,
      .b_interface_class = 0xff,
      .b_interface_sub_class = 0,
      .b_interface_protocol = 0,
      .i_interface = gen2_str_idx,
  };
  usb_endpoint_info_descriptor_t ep_desc = {
      .b_length = sizeof(usb_endpoint_info_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = gen2_ep,
      .bm_attributes = static_cast<uint8_t>(fdescriptor::EndpointType::kBulk),
      .w_max_packet_size = 512,
  };
  std::vector<uint8_t> descriptors(sizeof(intf_desc) + sizeof(ep_desc));
  memcpy(descriptors.data(), &intf_desc, sizeof(intf_desc));
  memcpy(descriptors.data() + sizeof(intf_desc), &ep_desc, sizeof(ep_desc));
  auto gen2_conf_res = fn0_gen2->Configure(fidl::VectorView<uint8_t>::FromExternal(descriptors),
                                           std::move(fake_gen2_ep));
  ASSERT_TRUE(gen2_conf_res.ok()) << gen2_conf_res.FormatDescription();
  ASSERT_OK(gen2_conf_res.value());
  ExpectState(UsbPeripheral::DeviceState::kPeripheralReady);

  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { EXPECT_TRUE(env.dci().freed_endpoints().empty()); });
  dut().RunInDriverContext([gen2_intf, gen2_ep, gen2_str_idx](UsbPeripheral& driver) {
    auto alloc = driver.GetResourceAllocations(0);
    EXPECT_THAT(alloc.interface_nums, ::testing::ElementsAre(gen2_intf));
    EXPECT_THAT(alloc.endpoint_addrs, ::testing::ElementsAre(gen2_ep));
    EXPECT_THAT(alloc.string_indices, ::testing::ElementsAre(gen2_str_idx));
  });

  fdescriptor::wire::UsbSetup get_str = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestIn,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
      .w_value = usb_descriptor_w_value(fdescriptor::DescriptorType::kString, gen2_str_idx),
      .w_index = 0,
      .w_length = 256,
  };
  auto str_res = dci().buffer(arena)->Control(get_str, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(str_res.ok()) << str_res.FormatDescription();
  ASSERT_TRUE(str_res->is_ok());
  std::string decoded;
  const auto& raw = str_res->value()->read;
  for (size_t i = 2; i + 1 < raw.size(); i += 2) {
    decoded.push_back(static_cast<char>(raw[i]));
  }
  EXPECT_EQ(decoded, "gen2_connect_str");
}

// Verifies that when a function node unbinds mid-AllocResources() (same config_generation_,
// functions_[0] becomes nullptr while functions_[1] stays live), completing the stale in-flight
// AllocEndpoint() frees the orphaned endpoint without touching the sibling function's resources.
TEST_F(UnmanagedUsbPeripheralReadyTest,
       AllocResourcesFunctionUnbindMidAllocRollsBackOnlyUnboundFunction) {
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().SetHardwareInfo({}, true); });

  usb_peripheral_config::Config config;
  config.functions() = {"test", "cdc"};
  StartDriverWithConfig(config);

  WaitForChildNode("function-000");
  WaitForChildNode("function-001");

  // Allocate resources for sibling function-001 first so its resources are live in the same
  // config_generation_.
  auto fn1_res = ConnectFunction("function-001");
  ASSERT_OK(fn1_res);
  fidl::WireSyncClient<ffunction::UsbFunction> fn1_client = std::move(fn1_res.value());
  fidl::Arena arena;
  auto fn1_eps = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
  auto fn1_ep0 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  fn1_eps[0].direction = fdescriptor::wire::EndpointDirection::kIn;
  fn1_eps[0].ep_info = BulkEpInfo(arena);
  fn1_eps[0].max_packet_size = 512;
  fn1_eps[0].endpoint = std::move(fn1_ep0.server);
  auto fn1_strings = fidl::VectorView<fidl::StringView>(arena, 1);
  fn1_strings[0] = fidl::StringView(arena, "fn1_str");

  auto fn1_alloc = fn1_client->AllocResources(1, fn1_eps, fn1_strings);
  ASSERT_TRUE(fn1_alloc.ok()) << fn1_alloc.FormatDescription();
  ASSERT_TRUE(fn1_alloc->is_ok()) << zx_status_get_string(fn1_alloc->error_value());
  const uint8_t fn1_intf = fn1_alloc->value()->interface_nums[0];
  const uint8_t fn1_ep = fn1_alloc->value()->endpoint_addrs[0];
  const uint8_t fn1_str_idx = fn1_alloc->value()->string_indices[0];

  // Now hold the second AllocEndpoint() call for function-000.
  std::mutex alloc_lock;
  uint32_t alloc_calls = 0;
  std::optional<FakeDevice::AllocEndpointCompleterAsync> held_alloc;
  auto alloc_cleanup = fit::defer([&] {
    dut().RunInEnvironmentTypeContext(
        [](UsbPeripheralTestEnvironment& env) { env.dci().set_on_alloc_endpoint_async(nullptr); });
    std::optional<FakeDevice::AllocEndpointCompleterAsync> to_reply;
    {
      std::lock_guard lock(alloc_lock);
      to_reply = std::move(held_alloc);
      held_alloc.reset();
    }
    if (to_reply.has_value()) {
      to_reply->ReplyError(ZX_ERR_CANCELED);
    }
  });
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().set_on_alloc_endpoint_async([&](fdescriptor::wire::EndpointDirection,
                                              FakeDevice::AllocEndpointCompleterAsync completer) {
      std::lock_guard lock(alloc_lock);
      if (alloc_calls++ == 0) {
        completer.ReplySuccess(0x82);
        return;
      }
      held_alloc.emplace(std::move(completer));
    });
  });

  auto fn0_res = ConnectFunction("function-000");
  ASSERT_OK(fn0_res);
  fidl::WireSharedClient<ffunction::UsbFunction> fn0_async(
      fn0_res.value().TakeClientEnd(), fdf::Dispatcher::GetCurrent()->async_dispatcher());

  auto fn0_eps = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 2);
  auto fn0_ep0 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  auto fn0_ep1 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  fn0_eps[0].direction = fdescriptor::wire::EndpointDirection::kIn;
  fn0_eps[0].ep_info = BulkEpInfo(arena);
  fn0_eps[0].max_packet_size = 512;
  fn0_eps[0].endpoint = std::move(fn0_ep0.server);
  fn0_eps[1].direction = fdescriptor::wire::EndpointDirection::kIn;
  fn0_eps[1].ep_info = BulkEpInfo(arena);
  fn0_eps[1].max_packet_size = 512;
  fn0_eps[1].endpoint = std::move(fn0_ep1.server);
  auto fn0_strings = fidl::VectorView<fidl::StringView>(arena, 1);
  fn0_strings[0] = fidl::StringView(arena, "fn0_str");

  fn0_async->AllocResources(1, fn0_eps, fn0_strings)
      .ThenExactlyOnce([](fidl::WireUnownedResult<ffunction::UsbFunction::AllocResources>& res) {
        if (res.ok()) {
          EXPECT_TRUE(res->is_error());
        }
      });

  dut().runtime().RunUntil([&] {
    std::lock_guard lock(alloc_lock);
    return held_alloc.has_value();
  });

  // Unbind function-000 while its second AllocEndpoint() is still in flight.
  SimulateFunctionUnbind({"function-000"});
  dut().runtime().RunUntil([&] {
    bool cleared = false;
    dut().RunInDriverContext([&](UsbPeripheral& driver) {
      cleared = driver.active_functions_count() == 1u &&
                driver.GetResourceAllocations(0).interface_nums.empty();
    });
    if (!cleared) {
      return false;
    }
    return dut().RunInEnvironmentTypeContext<bool>([](UsbPeripheralTestEnvironment& env) {
      return env.dci().freed_endpoints() == std::vector<uint8_t>{0x82};
    });
  });

  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().clear_freed_endpoints(); });

  {
    std::optional<FakeDevice::AllocEndpointCompleterAsync> to_reply;
    {
      std::lock_guard lock(alloc_lock);
      to_reply = std::move(held_alloc);
      held_alloc.reset();
    }
    ASSERT_TRUE(to_reply.has_value());
    to_reply->ReplySuccess(0x83);
  }

  dut().runtime().RunUntil([&] {
    return dut().RunInEnvironmentTypeContext<bool>(
        [](UsbPeripheralTestEnvironment& env) { return !env.dci().freed_endpoints().empty(); });
  });

  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    EXPECT_THAT(env.dci().freed_endpoints(), ::testing::ElementsAre(uint8_t{0x83}));
  });
  dut().RunInDriverContext([fn1_intf, fn1_ep, fn1_str_idx](UsbPeripheral& driver) {
    auto alloc0 = driver.GetResourceAllocations(0);
    EXPECT_TRUE(alloc0.interface_nums.empty());
    EXPECT_TRUE(alloc0.endpoint_addrs.empty());
    EXPECT_TRUE(alloc0.string_indices.empty());

    auto alloc1 = driver.GetResourceAllocations(1);
    EXPECT_THAT(alloc1.interface_nums, ::testing::ElementsAre(fn1_intf));
    EXPECT_THAT(alloc1.endpoint_addrs, ::testing::ElementsAre(fn1_ep));
    EXPECT_THAT(alloc1.string_indices, ::testing::ElementsAre(fn1_str_idx));
  });

  fdescriptor::wire::UsbSetup get_str = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestIn,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
      .w_value = usb_descriptor_w_value(fdescriptor::DescriptorType::kString, fn1_str_idx),
      .w_index = 0,
      .w_length = 256,
  };
  auto str_res = dci().buffer(arena)->Control(get_str, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(str_res.ok()) << str_res.FormatDescription();
  ASSERT_TRUE(str_res->is_ok());
  std::string decoded;
  const auto& raw = str_res->value()->read;
  for (size_t i = 2; i + 1 < raw.size(); i += 2) {
    decoded.push_back(static_cast<char>(raw[i]));
  }
  EXPECT_EQ(decoded, "fn1_str");
}

// Verifies that closing the UsbFunction client channel mid-AllocResources() releases its
// allocated resources, clears alloc_in_progress_ so a restarted client can allocate immediately,
// cancels the stale allocation chain without calling ConnectToEndpoint or clobbering the restarted
// client's in-flight allocation or sibling function resources, and frees any late DCI endpoint.
TEST_F(UnmanagedUsbPeripheralReadyTest,
       AllocResourcesClientCloseMidAllocRollsBackAndAllowsRestart) {
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().SetHardwareInfo({}, true); });

  usb_peripheral_config::Config config;
  config.functions() = {"test", "cdc"};
  StartDriverWithConfig(config);

  WaitForChildNode("function-000");
  WaitForChildNode("function-001");

  std::mutex connect_lock;
  std::vector<uint8_t> connected_eps;
  auto connect_cleanup = fit::defer([&] {
    dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
      env.dci().set_on_connect_to_endpoint_async(nullptr);
    });
  });
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().set_on_connect_to_endpoint_async(
        [&](uint8_t ep_addr, fidl::ServerEnd<fendpoint::Endpoint>,
            FakeDevice::ConnectToEndpointCompleterAsync completer) {
          {
            std::lock_guard lock(connect_lock);
            connected_eps.push_back(ep_addr);
          }
          completer.ReplySuccess();
        });
  });

  // Allocate resources for sibling function-001 first so its resources are live in the same
  // config_generation_.
  auto fn1_res = ConnectFunction("function-001");
  ASSERT_OK(fn1_res);
  fidl::WireSyncClient<ffunction::UsbFunction> fn1_client = std::move(fn1_res.value());
  fidl::Arena arena;
  auto fn1_eps = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
  auto fn1_ep0 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  fn1_eps[0].direction = fdescriptor::wire::EndpointDirection::kIn;
  fn1_eps[0].ep_info = BulkEpInfo(arena);
  fn1_eps[0].max_packet_size = 512;
  fn1_eps[0].endpoint = std::move(fn1_ep0.server);
  auto fn1_strings = fidl::VectorView<fidl::StringView>(arena, 1);
  fn1_strings[0] = fidl::StringView(arena, "fn1_str");

  auto fn1_alloc = fn1_client->AllocResources(1, fn1_eps, fn1_strings);
  ASSERT_TRUE(fn1_alloc.ok()) << fn1_alloc.FormatDescription();
  ASSERT_TRUE(fn1_alloc->is_ok()) << zx_status_get_string(fn1_alloc->error_value());
  const uint8_t fn1_intf = fn1_alloc->value()->interface_nums[0];
  const uint8_t fn1_ep = fn1_alloc->value()->endpoint_addrs[0];
  const uint8_t fn1_str_idx = fn1_alloc->value()->string_indices[0];

  // Hold both the second AllocEndpoint() for the initial function-000 client and the first
  // AllocEndpoint() for the restarted function-000 client.
  std::mutex alloc_lock;
  uint32_t alloc_calls = 0;
  std::optional<FakeDevice::AllocEndpointCompleterAsync> held_stale_alloc;
  std::optional<FakeDevice::AllocEndpointCompleterAsync> held_restarted_alloc;
  auto alloc_cleanup = fit::defer([&] {
    dut().RunInEnvironmentTypeContext(
        [](UsbPeripheralTestEnvironment& env) { env.dci().set_on_alloc_endpoint_async(nullptr); });
    std::optional<FakeDevice::AllocEndpointCompleterAsync> stale_to_reply;
    std::optional<FakeDevice::AllocEndpointCompleterAsync> restarted_to_reply;
    {
      std::lock_guard lock(alloc_lock);
      stale_to_reply = std::move(held_stale_alloc);
      restarted_to_reply = std::move(held_restarted_alloc);
      held_stale_alloc.reset();
      held_restarted_alloc.reset();
    }
    if (stale_to_reply.has_value()) {
      stale_to_reply->ReplyError(ZX_ERR_CANCELED);
    }
    if (restarted_to_reply.has_value()) {
      restarted_to_reply->ReplyError(ZX_ERR_CANCELED);
    }
  });
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().set_on_alloc_endpoint_async([&](fdescriptor::wire::EndpointDirection,
                                              FakeDevice::AllocEndpointCompleterAsync completer) {
      std::lock_guard lock(alloc_lock);
      uint32_t call = alloc_calls++;
      if (call == 0) {
        completer.ReplySuccess(0x82);
      } else if (call == 1) {
        held_stale_alloc.emplace(std::move(completer));
      } else {
        held_restarted_alloc.emplace(std::move(completer));
      }
    });
  });

  auto fn0_res = ConnectFunction("function-000");
  ASSERT_OK(fn0_res);
  fidl::WireSharedClient<ffunction::UsbFunction> fn0_async(
      fn0_res.value().TakeClientEnd(), fdf::Dispatcher::GetCurrent()->async_dispatcher());

  auto fn0_eps = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 2);
  auto fn0_ep0 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  auto fn0_ep1 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  fn0_eps[0].direction = fdescriptor::wire::EndpointDirection::kIn;
  fn0_eps[0].ep_info = BulkEpInfo(arena);
  fn0_eps[0].max_packet_size = 512;
  fn0_eps[0].endpoint = std::move(fn0_ep0.server);
  fn0_eps[1].direction = fdescriptor::wire::EndpointDirection::kIn;
  fn0_eps[1].ep_info = BulkEpInfo(arena);
  fn0_eps[1].max_packet_size = 512;
  fn0_eps[1].endpoint = std::move(fn0_ep1.server);
  auto fn0_strings = fidl::VectorView<fidl::StringView>(arena, 1);
  fn0_strings[0] = fidl::StringView(arena, "fn0_str");

  fn0_async->AllocResources(1, fn0_eps, fn0_strings)
      .ThenExactlyOnce([](fidl::WireUnownedResult<ffunction::UsbFunction::AllocResources>&) {});

  dut().runtime().RunUntil([&] {
    std::lock_guard lock(alloc_lock);
    return held_stale_alloc.has_value();
  });

  // Close the UsbFunction client channel while its second AllocEndpoint() is still in flight.
  fn0_async = {};
  dut().runtime().RunUntil([&] {
    bool released = false;
    dut().RunInDriverContext([&](UsbPeripheral& driver) {
      released = driver.GetResourceAllocations(0).interface_nums.empty();
    });
    if (!released) {
      return false;
    }
    return dut().RunInEnvironmentTypeContext<bool>([](UsbPeripheralTestEnvironment& env) {
      return env.dci().freed_endpoints() == std::vector<uint8_t>{0x82};
    });
  });

  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().clear_freed_endpoints(); });

  // A restarted client must be able to start AllocResources() immediately before the stale
  // AllocEndpoint() RPC completes.
  auto fn0_restarted_res = ConnectFunction("function-000");
  ASSERT_OK(fn0_restarted_res);
  fidl::WireSharedClient<ffunction::UsbFunction> fn0_restarted_async(
      fn0_restarted_res.value().TakeClientEnd(), fdf::Dispatcher::GetCurrent()->async_dispatcher());

  auto restarted_eps = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
  auto restarted_ep0 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  restarted_eps[0].direction = fdescriptor::wire::EndpointDirection::kIn;
  restarted_eps[0].ep_info = BulkEpInfo(arena);
  restarted_eps[0].max_packet_size = 512;
  restarted_eps[0].endpoint = std::move(restarted_ep0.server);
  auto restarted_strings = fidl::VectorView<fidl::StringView>(arena, 1);
  restarted_strings[0] = fidl::StringView(arena, "fn0_restarted_str");

  bool restarted_done = false;
  uint8_t restarted_intf = 0;
  uint8_t restarted_ep = 0;
  uint8_t restarted_str_idx = 0;
  fn0_restarted_async->AllocResources(1, restarted_eps, restarted_strings)
      .ThenExactlyOnce([&](fidl::WireUnownedResult<ffunction::UsbFunction::AllocResources>& res) {
        ASSERT_TRUE(res.ok()) << res.FormatDescription();
        ASSERT_TRUE(res->is_ok()) << zx_status_get_string(res->error_value());
        ASSERT_EQ(res->value()->interface_nums.size(), 1u);
        ASSERT_EQ(res->value()->endpoint_addrs.size(), 1u);
        ASSERT_EQ(res->value()->string_indices.size(), 1u);
        restarted_intf = res->value()->interface_nums[0];
        restarted_ep = res->value()->endpoint_addrs[0];
        restarted_str_idx = res->value()->string_indices[0];
        restarted_done = true;
      });

  dut().runtime().RunUntil([&] {
    std::lock_guard lock(alloc_lock);
    return held_restarted_alloc.has_value();
  });

  // Complete the stale AllocEndpoint(); it must free 0x83 without wiping the restarted client's
  // allocations or clearing the restarted client's alloc_in_progress_.
  {
    std::optional<FakeDevice::AllocEndpointCompleterAsync> to_reply;
    {
      std::lock_guard lock(alloc_lock);
      to_reply = std::move(held_stale_alloc);
      held_stale_alloc.reset();
    }
    ASSERT_TRUE(to_reply.has_value());
    to_reply->ReplySuccess(0x83);
  }

  dut().runtime().RunUntil([&] {
    return dut().RunInEnvironmentTypeContext<bool>(
        [](UsbPeripheralTestEnvironment& env) { return !env.dci().freed_endpoints().empty(); });
  });

  // Verify the restarted client's alloc_in_progress_ is still true by checking Configure() fails
  // with ZX_ERR_BAD_STATE while its AllocEndpoint() is in flight.
  auto fake_intf_eps = fidl::CreateEndpoints<ffunction::UsbFunctionInterface>();
  ASSERT_OK(fake_intf_eps);
  bool configure_rejected = false;
  uint8_t dummy_desc[] = {0x09, 0x04, 0x00, 0x00, 0x00, 0xFF, 0x00, 0x00, 0x00};
  fn0_restarted_async
      ->Configure(fidl::VectorView<uint8_t>::FromExternal(dummy_desc),
                  std::move(fake_intf_eps->client))
      .ThenExactlyOnce([&](fidl::WireUnownedResult<ffunction::UsbFunction::Configure>& res) {
        ASSERT_TRUE(res.ok()) << res.FormatDescription();
        ASSERT_TRUE(res->is_error());
        EXPECT_EQ(res->error_value(), ZX_ERR_BAD_STATE);
        configure_rejected = true;
      });
  dut().runtime().RunUntil([&] { return configure_rejected; });

  // Now complete the restarted client's AllocEndpoint().
  {
    std::optional<FakeDevice::AllocEndpointCompleterAsync> to_reply;
    {
      std::lock_guard lock(alloc_lock);
      to_reply = std::move(held_restarted_alloc);
      held_restarted_alloc.reset();
    }
    ASSERT_TRUE(to_reply.has_value());
    to_reply->ReplySuccess(0x84);
  }
  dut().runtime().RunUntil([&] { return restarted_done; });
  EXPECT_EQ(restarted_ep, 0x84);

  {
    std::lock_guard lock(connect_lock);
    EXPECT_THAT(connected_eps, ::testing::ElementsAre(fn1_ep, uint8_t{0x84}));
  }
  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    EXPECT_THAT(env.dci().freed_endpoints(), ::testing::ElementsAre(uint8_t{0x83}));
  });
  dut().RunInDriverContext([&](UsbPeripheral& driver) {
    auto alloc0 = driver.GetResourceAllocations(0);
    EXPECT_THAT(alloc0.interface_nums, ::testing::ElementsAre(restarted_intf));
    EXPECT_THAT(alloc0.endpoint_addrs, ::testing::ElementsAre(uint8_t{0x84}));
    EXPECT_THAT(alloc0.string_indices, ::testing::ElementsAre(restarted_str_idx));

    auto alloc1 = driver.GetResourceAllocations(1);
    EXPECT_THAT(alloc1.interface_nums, ::testing::ElementsAre(fn1_intf));
    EXPECT_THAT(alloc1.endpoint_addrs, ::testing::ElementsAre(fn1_ep));
    EXPECT_THAT(alloc1.string_indices, ::testing::ElementsAre(fn1_str_idx));
  });
}

TEST_F(UsbPeripheralDualFunctionTest, FreedNonTrailingStringDescriptorStalls) {
  zx::result fn0_client_res = ConnectFunction("function-000");
  ASSERT_OK(fn0_client_res);
  fidl::WireSyncClient<ffunction::UsbFunction> fn0_client = std::move(fn0_client_res.value());

  zx::result fn1_client_res = ConnectFunction("function-001");
  ASSERT_OK(fn1_client_res);
  fidl::WireSyncClient<ffunction::UsbFunction> fn1_client = std::move(fn1_client_res.value());

  fidl::Arena arena;
  auto strings0 = fidl::VectorView<fidl::StringView>(arena, 1);
  strings0[0] = fidl::StringView(arena, "func0_str");
  auto alloc0 = fn0_client->AllocResources(0, {}, strings0);
  ASSERT_TRUE(alloc0.ok());
  ASSERT_OK(alloc0.value());
  uint8_t str_idx_0 = alloc0->value()->string_indices[0];

  auto strings1 = fidl::VectorView<fidl::StringView>(arena, 1);
  strings1[0] = fidl::StringView(arena, "func1_str");
  auto alloc1 = fn1_client->AllocResources(0, {}, strings1);
  ASSERT_TRUE(alloc1.ok());
  ASSERT_OK(alloc1.value());
  uint8_t str_idx_1 = alloc1->value()->string_indices[0];
  ASSERT_LT(str_idx_0, str_idx_1);

  auto make_get_string_setup = [](uint8_t str_idx, uint16_t lang_id = 0x0409,
                                  uint16_t w_length = 255) {
    return fdescriptor::wire::UsbSetup{
        .bm_request_type = kStandardDeviceIn,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
        .w_value = usb_descriptor_w_value(fdescriptor::DescriptorType::kString, str_idx),
        .w_index = lang_id,
        .w_length = w_length,
    };
  };

  // Both string descriptors are valid while both functions hold allocations.
  {
    auto res0 =
        dci().buffer(arena)->Control(make_get_string_setup(str_idx_0), fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res0.ok());
    ASSERT_OK(res0.value());
    EXPECT_GT(res0->value()->read.size(), 2u);

    auto res1 =
        dci().buffer(arena)->Control(make_get_string_setup(str_idx_1), fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res1.ok());
    ASSERT_OK(res1.value());
    EXPECT_GT(res1->value()->read.size(), 2u);
  }

  // Close function-000 so its non-trailing string slot (str_idx_0) is freed while str_idx_1
  // remains allocated.
  fn0_client = {};
  dut().runtime().RunUntil([&] {
    UsbPeripheral::ResourceAllocations allocations;
    dut().RunInDriverContext(
        [&](UsbPeripheral& peripheral) { allocations = peripheral.GetResourceAllocations(0); });
    return allocations.string_indices.empty();
  });

  // Requesting the freed non-trailing string index or an out-of-range index must fail with
  // ZX_ERR_INVALID_ARGS, while str_idx_1 remains valid.
  {
    auto res0 =
        dci().buffer(arena)->Control(make_get_string_setup(str_idx_0), fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res0.ok());
    ASSERT_TRUE(res0->is_error());
    EXPECT_STATUS(res0->error_value(), ZX_ERR_INVALID_ARGS);

    auto res_oob =
        dci().buffer(arena)->Control(make_get_string_setup(255), fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res_oob.ok());
    ASSERT_TRUE(res_oob->is_error());
    EXPECT_STATUS(res_oob->error_value(), ZX_ERR_INVALID_ARGS);

    auto res1 =
        dci().buffer(arena)->Control(make_get_string_setup(str_idx_1), fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res1.ok());
    ASSERT_OK(res1.value());
    EXPECT_GT(res1->value()->read.size(), 2u);
  }
}

TEST_F(UsbPeripheralFunctionTest, StringDescriptorUtf8ToUtf16LeEncoding) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  // UTF-8 string containing 1-byte ('A' U+0041), 2-byte ('é' U+00E9), 3-byte ('€' U+20AC),
  // and 4-byte ('😀' U+1F600 -> surrogate pair 0xD83D, 0xDE00) sequences, plus max BMP and empty
  // strings.
  auto strings = fidl::VectorView<fidl::StringView>(arena, 3);
  strings[0] = fidl::StringView(arena, "A\xC3\xA9\xE2\x82\xAC\xF0\x9F\x98\x80");
  std::string max_bmp(126, 'B');
  strings[1] = fidl::StringView(arena, max_bmp);
  strings[2] = fidl::StringView(arena, "");

  auto alloc_res = function_client->AllocResources(0, {}, strings);
  ASSERT_TRUE(alloc_res.ok());
  ASSERT_OK(alloc_res.value());
  uint8_t str_idx = alloc_res->value()->string_indices[0];
  uint8_t max_bmp_str_idx = alloc_res->value()->string_indices[1];
  uint8_t empty_str_idx = alloc_res->value()->string_indices[2];

  // FIDL enforces valid UTF-8 and MAX_STRING_LEN (126), so allocate malformed UTF-8 and
  // >126-byte boundary strings directly on the driver instance.
  // Truncated 2-byte (\xC3), overlong 2-byte (\xC0\x80), overlong 3-byte (\xE0\x80\x80), UTF-16
  // surrogate (\xED\xA0\x80), >U+10FFFF 4-byte (\xF4\x90\x80\x80), stray continuation (\x80),
  // invalid lead byte (\xFF), and truncated 4-byte at EOF (\xF0\x9F\x98).
  constexpr std::string_view kMalformedUtf8 =
      "\xC3\xC0\x80\xE0\x80\x80\xED\xA0\x80\xF4\x90\x80\x80\x80\xFF\xF0\x9F\x98";
  zx::result<UsbPeripheral::ResourceAllocations> extra_alloc_res = zx::error(ZX_ERR_INTERNAL);
  bool extra_alloc_called = false;
  dut().RunInDriverContext([&](UsbPeripheral& peripheral) {
    std::vector<std::string> extra_strings = {
        std::string(kMalformedUtf8),
        std::string(125, 'A') + "\xF0\x9F\x9A\x80Z",
        std::string(127, 'C'),
    };
    peripheral.AllocResources(0, 0, {}, std::move(extra_strings),
                              [&](zx::result<UsbPeripheral::ResourceAllocations> res) {
                                extra_alloc_res = std::move(res);
                                extra_alloc_called = true;
                              });
  });
  ASSERT_TRUE(extra_alloc_called);
  ASSERT_OK(extra_alloc_res);
  ASSERT_EQ(extra_alloc_res->string_indices.size(), 3u);
  uint8_t malformed_str_idx = extra_alloc_res->string_indices[0];
  uint8_t boundary_str_idx = extra_alloc_res->string_indices[1];
  uint8_t overflow_bmp_str_idx = extra_alloc_res->string_indices[2];

  auto make_get_str = [](uint8_t idx, uint16_t lang_id = 0x0409, uint16_t w_length = 255) {
    return fdescriptor::wire::UsbSetup{
        .bm_request_type = kStandardDeviceIn,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
        .w_value = usb_descriptor_w_value(fdescriptor::DescriptorType::kString, idx),
        .w_index = lang_id,
        .w_length = w_length,
    };
  };

  auto res = dci().buffer(arena)->Control(make_get_str(str_idx), fidl::VectorView<uint8_t>());
  ASSERT_TRUE(res.ok());
  ASSERT_OK(res.value());

  const std::vector<uint8_t> expected = {
      12,   fidl::ToUnderlying(fdescriptor::DescriptorType::kString), 0x41,
      0x00,  // 'A' (U+0041)
      0xE9,
      0x00,  // 'é' (U+00E9)
      0xAC,
      0x20,  // '€' (U+20AC)
      0x3D,
      0xD8,  // '😀' high surrogate (0xD83D)
      0x00,
      0xDE,  // '😀' low surrogate (0xDE00)
  };
  std::vector<uint8_t> actual(res->value()->read.begin(), res->value()->read.end());
  EXPECT_EQ(actual, expected);

  // An allocated empty string returns only the 2-byte descriptor header (bLength == 2).
  auto empty_res =
      dci().buffer(arena)->Control(make_get_str(empty_str_idx), fidl::VectorView<uint8_t>());
  ASSERT_TRUE(empty_res.ok());
  ASSERT_OK(empty_res.value());
  ASSERT_EQ(empty_res->value()->read.size(), 2u);
  EXPECT_EQ(empty_res->value()->read[0], 2u);
  EXPECT_EQ(empty_res->value()->read[1], fidl::ToUnderlying(fdescriptor::DescriptorType::kString));

  // Malformed UTF-8 bytes each emit U+FFFD (0xFD, 0xFF in UTF-16LE).
  constexpr size_t kExpectedMalformedLen = 2 + (kMalformedUtf8.size() * 2);
  auto malformed_res =
      dci().buffer(arena)->Control(make_get_str(malformed_str_idx), fidl::VectorView<uint8_t>());
  ASSERT_TRUE(malformed_res.ok());
  ASSERT_OK(malformed_res.value());
  ASSERT_EQ(malformed_res->value()->read.size(), kExpectedMalformedLen);
  EXPECT_EQ(malformed_res->value()->read[0], kExpectedMalformedLen);
  for (size_t i = 2; i < kExpectedMalformedLen; i += 2) {
    EXPECT_EQ(malformed_res->value()->read[i], 0xFDu);
    EXPECT_EQ(malformed_res->value()->read[i + 1], 0xFFu);
  }

  // Exact 126-code-unit BMP string fills 254 bytes; 127-code-unit BMP string truncates to 254.
  for (uint8_t idx : {max_bmp_str_idx, overflow_bmp_str_idx}) {
    auto max_res = dci().buffer(arena)->Control(make_get_str(idx), fidl::VectorView<uint8_t>());
    ASSERT_TRUE(max_res.ok());
    ASSERT_OK(max_res.value());
    ASSERT_EQ(max_res->value()->read.size(), 254u);
    EXPECT_EQ(max_res->value()->read[0], 254u);
    EXPECT_EQ(max_res->value()->read[1], fidl::ToUnderlying(fdescriptor::DescriptorType::kString));
  }

  // 125 ASCII characters (250 UTF-16LE bytes) followed by a 4-byte supplementary character (4
  // UTF-16LE bytes) and trailing ASCII 'Z' exceeds the 126-code-unit (252-payload-byte) limit by
  // 1 code unit and must stop cleanly at bLength == 252 without emitting an unpaired surrogate or
  // appending the trailing 'Z'.
  auto boundary_res =
      dci().buffer(arena)->Control(make_get_str(boundary_str_idx), fidl::VectorView<uint8_t>());
  ASSERT_TRUE(boundary_res.ok());
  ASSERT_OK(boundary_res.value());
  ASSERT_EQ(boundary_res->value()->read.size(), 252u);
  EXPECT_EQ(boundary_res->value()->read[0], 252u);
  EXPECT_EQ(boundary_res->value()->read[1],
            fidl::ToUnderlying(fdescriptor::DescriptorType::kString));

  // Short wLength and zero wLength truncate cleanly while preserving bLength in header reads.
  auto short_res =
      dci().buffer(arena)->Control(make_get_str(str_idx, 0x0409, 2), fidl::VectorView<uint8_t>());
  ASSERT_TRUE(short_res.ok());
  ASSERT_OK(short_res.value());
  ASSERT_EQ(short_res->value()->read.size(), 2u);
  EXPECT_EQ(short_res->value()->read[0], 12u);
  EXPECT_EQ(short_res->value()->read[1], fidl::ToUnderlying(fdescriptor::DescriptorType::kString));

  auto zero_res =
      dci().buffer(arena)->Control(make_get_str(str_idx, 0x0409, 0), fidl::VectorView<uint8_t>());
  ASSERT_TRUE(zero_res.ok());
  ASSERT_OK(zero_res.value());
  EXPECT_EQ(zero_res->value()->read.size(), 0u);

  // LANGID validation: index 0 returns the LANGID list for all languages (USB 2.0 §9.6.7 /
  // USB 3.2 §9.6.9); index > 0 accepts 0x0409 or default 0x0000 and rejects unsupported non-zero
  // LANGIDs.
  const std::vector<uint8_t> expected_lang0 = {
      4,
      fidl::ToUnderlying(fdescriptor::DescriptorType::kString),
      0x09,
      0x04,
  };
  for (uint16_t lang0_windex : {uint16_t{0x0000}, uint16_t{0x0409}}) {
    auto lang0_ok =
        dci().buffer(arena)->Control(make_get_str(0, lang0_windex), fidl::VectorView<uint8_t>());
    ASSERT_TRUE(lang0_ok.ok());
    ASSERT_OK(lang0_ok.value());
    std::vector<uint8_t> actual_lang0(lang0_ok->value()->read.begin(),
                                      lang0_ok->value()->read.end());
    EXPECT_EQ(actual_lang0, expected_lang0);
  }

  auto default_lang_res =
      dci().buffer(arena)->Control(make_get_str(str_idx, 0x0000), fidl::VectorView<uint8_t>());
  ASSERT_TRUE(default_lang_res.ok());
  ASSERT_OK(default_lang_res.value());
  std::vector<uint8_t> actual_default_lang(default_lang_res->value()->read.begin(),
                                           default_lang_res->value()->read.end());
  EXPECT_EQ(actual_default_lang, expected);

  auto bad_lang_res =
      dci().buffer(arena)->Control(make_get_str(str_idx, 0x0407), fidl::VectorView<uint8_t>());
  ASSERT_TRUE(bad_lang_res.ok());
  ASSERT_TRUE(bad_lang_res->is_error());
  EXPECT_STATUS(bad_lang_res->error_value(), ZX_ERR_NOT_SUPPORTED);
}

TEST_F(UsbPeripheralFunctionTest, OtherSpeedConfigurationAdjustsBulkMaxPacketSize) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  zx::result fake_function_result = BindFakeFunction();
  ASSERT_OK(fake_function_result);
  auto [fake_function, fake_function_endpoint] = std::move(fake_function_result.value());

  fidl::Arena arena;
  auto bulk_ep_ends = fidl::Endpoints<fendpoint::Endpoint>::Create();
  auto intr_ep_ends = fidl::Endpoints<fendpoint::Endpoint>::Create();
  auto ep_resources = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 2);
  ep_resources[0].direction = fdescriptor::EndpointDirection::kIn;
  ep_resources[0].ep_info = BulkEpInfo(arena);
  ep_resources[0].max_packet_size = 512;
  ep_resources[0].endpoint = std::move(bulk_ep_ends.server);
  ep_resources[1].direction = fdescriptor::EndpointDirection::kIn;
  ep_resources[1].ep_info = InterruptEpInfo(arena);
  ep_resources[1].max_packet_size = 16;
  ep_resources[1].endpoint = std::move(intr_ep_ends.server);

  auto alloc_res = function_client->AllocResources(1, ep_resources, {});
  ASSERT_TRUE(alloc_res.ok()) << alloc_res.FormatDescription();
  ASSERT_OK(alloc_res.value());
  ASSERT_EQ(alloc_res->value()->endpoint_addrs.size(), 2u);

  struct FunctionDesc {
    usb_interface_info_descriptor_t intf;
    usb_endpoint_info_descriptor_t bulk_ep;
    usb_endpoint_info_descriptor_t intr_ep;
  } __attribute__((packed)) func_desc = {
      .intf = {
          .b_length = sizeof(usb_interface_info_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
          .b_interface_number = alloc_res->value()->interface_nums[0],
          .b_alternate_setting = 0,
          .b_num_endpoints = 2,
          .b_interface_class = 8,
          .b_interface_sub_class = 6,
          .b_interface_protocol = 80,
          .i_interface = 0,
      },
      .bulk_ep = {
          .b_length = sizeof(usb_endpoint_info_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
          .b_endpoint_address = alloc_res->value()->endpoint_addrs[0],
          .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
          .w_max_packet_size = htole16(512),
          .b_interval = 0,
      },
      .intr_ep = {
          .b_length = sizeof(usb_endpoint_info_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
          .b_endpoint_address = alloc_res->value()->endpoint_addrs[1],
          .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kInterrupt),
          .w_max_packet_size = htole16(16),
          .b_interval = 4,
      },
  };
  auto cfg_res =
      function_client->Configure(fidl::VectorView<uint8_t>::FromExternal(
                                     reinterpret_cast<uint8_t*>(&func_desc), sizeof(func_desc)),
                                 std::move(fake_function_endpoint));
  ASSERT_TRUE(cfg_res.ok()) << cfg_res.FormatDescription();
  ASSERT_OK(cfg_res.value());

  ExpectControllerStarted(true);
  ASSERT_OK(dci()->SetSpeed(fdescriptor::UsbSpeed::kHigh).status());
  ASSERT_OK(dci()->SetConnected(true).status());

  constexpr size_t kExpectedTotalLen =
      sizeof(usb_configuration_descriptor_t) + sizeof(FunctionDesc);
  constexpr size_t kBulkEpOffset =
      sizeof(usb_configuration_descriptor_t) + sizeof(usb_interface_info_descriptor_t);
  constexpr size_t kIntrEpOffset = kBulkEpOffset + sizeof(usb_endpoint_info_descriptor_t);

  auto make_get_desc = [](fdescriptor::DescriptorType desc_type, uint8_t desc_idx = 0,
                          uint16_t w_index = 0, uint16_t w_length = 255) {
    return fdescriptor::wire::UsbSetup{
        .bm_request_type = kStandardDeviceIn,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
        .w_value = usb_descriptor_w_value(desc_type, desc_idx),
        .w_index = w_index,
        .w_length = w_length,
    };
  };

  // At High Speed, OTHER_SPEED_CONFIGURATION describes Full Speed (Bulk wMaxPacketSize = 64)
  // while leaving the Interrupt endpoint (16) and CONFIGURATION (Bulk = 512) unchanged.
  {
    auto other_res = dci().buffer(arena)->Control(
        make_get_desc(fdescriptor::DescriptorType::kOtherSpeedConfiguration),
        fidl::VectorView<uint8_t>());
    ASSERT_TRUE(other_res.ok());
    ASSERT_OK(other_res.value());
    ASSERT_EQ(other_res->value()->read.size(), kExpectedTotalLen);
    EXPECT_EQ(other_res->value()->read[1],
              fidl::ToUnderlying(fdescriptor::DescriptorType::kOtherSpeedConfiguration));
    usb_configuration_descriptor_t cfg_hdr;
    memcpy(&cfg_hdr, other_res->value()->read.data(), sizeof(cfg_hdr));
    EXPECT_EQ(le16toh(cfg_hdr.w_total_length), kExpectedTotalLen);

    usb_endpoint_info_descriptor_t bulk_ep;
    memcpy(&bulk_ep, other_res->value()->read.data() + kBulkEpOffset, sizeof(bulk_ep));
    EXPECT_EQ(le16toh(bulk_ep.w_max_packet_size), 64u);

    usb_endpoint_info_descriptor_t intr_ep;
    memcpy(&intr_ep, other_res->value()->read.data() + kIntrEpOffset, sizeof(intr_ep));
    EXPECT_EQ(le16toh(intr_ep.w_max_packet_size), 16u);

    auto cfg_res2 = dci().buffer(arena)->Control(
        make_get_desc(fdescriptor::DescriptorType::kConfiguration), fidl::VectorView<uint8_t>());
    ASSERT_TRUE(cfg_res2.ok());
    ASSERT_OK(cfg_res2.value());
    ASSERT_EQ(cfg_res2->value()->read.size(), kExpectedTotalLen);
    EXPECT_EQ(cfg_res2->value()->read[1],
              fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration));
    memcpy(&bulk_ep, cfg_res2->value()->read.data() + kBulkEpOffset, sizeof(bulk_ep));
    EXPECT_EQ(le16toh(bulk_ep.w_max_packet_size), 512u);
  }

  // Short-read and zero-length wLength truncation on OTHER_SPEED_CONFIGURATION.
  {
    auto short_res = dci().buffer(arena)->Control(
        make_get_desc(fdescriptor::DescriptorType::kOtherSpeedConfiguration, 0, 0,
                      sizeof(usb_configuration_descriptor_t)),
        fidl::VectorView<uint8_t>());
    ASSERT_TRUE(short_res.ok());
    ASSERT_OK(short_res.value());
    ASSERT_EQ(short_res->value()->read.size(), sizeof(usb_configuration_descriptor_t));
    usb_configuration_descriptor_t cfg_hdr;
    memcpy(&cfg_hdr, short_res->value()->read.data(), sizeof(cfg_hdr));
    EXPECT_EQ(cfg_hdr.b_descriptor_type,
              fidl::ToUnderlying(fdescriptor::DescriptorType::kOtherSpeedConfiguration));
    EXPECT_EQ(le16toh(cfg_hdr.w_total_length), kExpectedTotalLen);

    auto zero_res = dci().buffer(arena)->Control(
        make_get_desc(fdescriptor::DescriptorType::kOtherSpeedConfiguration, 0, 0, 0),
        fidl::VectorView<uint8_t>());
    ASSERT_TRUE(zero_res.ok());
    ASSERT_OK(zero_res.value());
    EXPECT_EQ(zero_res->value()->read.size(), 0u);
  }

  // Non-zero wIndex and out-of-range configuration index must stall.
  {
    auto bad_windex = dci().buffer(arena)->Control(
        make_get_desc(fdescriptor::DescriptorType::kOtherSpeedConfiguration, 0, 1),
        fidl::VectorView<uint8_t>());
    ASSERT_TRUE(bad_windex.ok());
    ASSERT_TRUE(bad_windex->is_error());
    EXPECT_STATUS(bad_windex->error_value(), ZX_ERR_NOT_SUPPORTED);

    auto bad_idx = dci().buffer(arena)->Control(
        make_get_desc(fdescriptor::DescriptorType::kOtherSpeedConfiguration, 1),
        fidl::VectorView<uint8_t>());
    ASSERT_TRUE(bad_idx.ok());
    ASSERT_TRUE(bad_idx->is_error());
    EXPECT_STATUS(bad_idx->error_value(), ZX_ERR_INVALID_ARGS);
  }

  // SuperSpeed, Enhanced SuperSpeed, Low-Speed, and Undefined speeds must reject
  // OTHER_SPEED_CONFIGURATION (including wLength == 0) per USB 3.2 §9.2.6.6 / §9.4.3 and
  // USB 2.0 §9.4.3 / §9.6.4.
  for (fdescriptor::UsbSpeed invalid_speed : {
           fdescriptor::UsbSpeed::kSuper,
           fdescriptor::UsbSpeed::kEnhancedSuper,
           fdescriptor::UsbSpeed::kLow,
           fdescriptor::UsbSpeed::kUndefined,
       }) {
    ASSERT_OK(dci()->SetSpeed(invalid_speed).status());
    for (uint16_t req_len : {uint16_t{255}, uint16_t{0}}) {
      auto res = dci().buffer(arena)->Control(
          make_get_desc(fdescriptor::DescriptorType::kOtherSpeedConfiguration, 0, 0, req_len),
          fidl::VectorView<uint8_t>());
      ASSERT_TRUE(res.ok());
      ASSERT_TRUE(res->is_error());
      EXPECT_STATUS(res->error_value(), ZX_ERR_NOT_SUPPORTED);
    }
  }

  // USB 3.x devices operating in USB 2.0 mode (High-Speed) must still serve
  // OTHER_SPEED_CONFIGURATION per USB 3.2 §9.2.6.6.
  ASSERT_OK(dci()->SetSpeed(fdescriptor::UsbSpeed::kHigh).status());
  dut().RunInDriverContext([](UsbPeripheral& driver) { driver.SetBcdUsbForTesting(USB_3_0); });
  {
    auto res = dci().buffer(arena)->Control(
        make_get_desc(fdescriptor::DescriptorType::kOtherSpeedConfiguration),
        fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok());
    ASSERT_OK(res.value());
    ASSERT_EQ(res->value()->read.size(), kExpectedTotalLen);
  }

  // USB 1.x devices (bcdUSB < 0x0200) are not High-Speed capable and must reject
  // OTHER_SPEED_CONFIGURATION per USB 2.0 §9.4.3 / §9.6.4.
  ASSERT_OK(dci()->SetSpeed(fdescriptor::UsbSpeed::kFull).status());
  dut().RunInDriverContext([](UsbPeripheral& driver) { driver.SetBcdUsbForTesting(0x0110); });
  {
    auto res = dci().buffer(arena)->Control(
        make_get_desc(fdescriptor::DescriptorType::kOtherSpeedConfiguration),
        fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok());
    ASSERT_TRUE(res->is_error());
    EXPECT_STATUS(res->error_value(), ZX_ERR_NOT_SUPPORTED);
  }
}

TEST_F(UsbPeripheralFunctionTest, ClearFunctionsDisconnectsExternalEndpointsAndAllowsRebind) {
  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    env.dci().set_keep_endpoints_on_stop_controller(true);
    env.dci().set_reject_already_bound(true);
    env.dci().clear_disconnected_endpoints();
  });

  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  auto endpoints = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
  endpoints[0].direction = fdescriptor::wire::EndpointDirection::kOut;
  endpoints[0].ep_info = BulkEpInfo(arena);
  endpoints[0].max_packet_size = 512;

  fidl::WireResult alloc_res =
      function_client->AllocResources(1, endpoints, fidl::VectorView<fidl::StringView>());
  ASSERT_TRUE(alloc_res.ok()) << alloc_res.FormatDescription();
  ASSERT_OK(alloc_res.value());
  ASSERT_EQ(alloc_res->value()->endpoint_addrs.size(), 1u);
  const uint8_t ep_addr = alloc_res->value()->endpoint_addrs[0];

  auto external_ep = fidl::Endpoints<fendpoint::Endpoint>::Create();
  fidl::WireResult connect_res =
      function_client->ConnectToEndpoint(ep_addr, std::move(external_ep.server));
  ASSERT_TRUE(connect_res.ok()) << connect_res.FormatDescription();
  ASSERT_OK(connect_res.value());

  zx::result peripheral_client_result = ConnectPeripheral();
  ASSERT_OK(peripheral_client_result);
  fidl::WireSyncClient<fperipheral::Device> peripheral_client =
      std::move(peripheral_client_result.value());

  fidl::WireResult clear_res = peripheral_client->ClearFunctions();
  ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();
  ExpectState(UsbPeripheral::DeviceState::kNoConfiguration);

  // ClearFunctions must have disconnected the allocated endpoint even while the external client
  // still holds its handle.
  dut().RunInEnvironmentTypeContext([ep_addr](UsbPeripheralTestEnvironment& env) {
    EXPECT_THAT(env.dci().disconnected_endpoints(), testing::ElementsAre(ep_addr));
    EXPECT_FALSE(env.dci().has_endpoint(ep_addr));
  });
  zx_signals_t observed = 0;
  EXPECT_OK(external_ep.client.channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(),
                                                  &observed));
  EXPECT_TRUE(observed & ZX_CHANNEL_PEER_CLOSED);

  // Re-configuring and binding the same physical endpoint succeeds without ZX_ERR_ALREADY_BOUND.
  fperipheral::wire::DeviceDescriptor device_desc =
      UsbPeripheralReadyTest::CreateTestDeviceDescriptor();
  auto configs = UsbPeripheralReadyTest::CreateTestFunctionDescriptors(arena);
  fidl::WireResult set_config_res = peripheral_client->SetConfiguration(device_desc, configs);
  ASSERT_TRUE(set_config_res.ok()) << set_config_res.FormatDescription();
  ASSERT_OK(set_config_res.value());

  zx::result new_function_result = ConnectFunction();
  ASSERT_OK(new_function_result);
  fidl::WireSyncClient<ffunction::UsbFunction> new_function_client =
      std::move(new_function_result.value());

  auto new_endpoints = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
  auto rebind_ep = fidl::Endpoints<fendpoint::Endpoint>::Create();
  new_endpoints[0].direction = fdescriptor::wire::EndpointDirection::kOut;
  new_endpoints[0].ep_info = BulkEpInfo(arena);
  new_endpoints[0].max_packet_size = 512;
  new_endpoints[0].endpoint = std::move(rebind_ep.server);

  fidl::WireResult realloc_res =
      new_function_client->AllocResources(1, new_endpoints, fidl::VectorView<fidl::StringView>());
  ASSERT_TRUE(realloc_res.ok()) << realloc_res.FormatDescription();
  ASSERT_OK(realloc_res.value());
  ASSERT_EQ(realloc_res->value()->endpoint_addrs.size(), 1u);
  EXPECT_EQ(realloc_res->value()->endpoint_addrs[0], ep_addr);
}

TEST_F(UsbPeripheralFunctionTest, DisconnectEndpointDuringClearFunctionsTeardownSucceeds) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  zx::result<uint8_t> ep_addr_result = ConfigureDefaultFunction(function_client, arena);
  ASSERT_OK(ep_addr_result);
  uint8_t ep_addr = ep_addr_result.value();
  uint8_t unallocated_ep_addr = static_cast<uint8_t>(ep_addr ^ 0x80u);

  auto bg_dispatcher = dut().runtime().StartBackgroundDispatcher()->async_dispatcher();
  fidl::WireSharedClient<ffunction::UsbFunction> shared_function_client(
      function_client.TakeClientEnd(), bg_dispatcher);

  auto disconnect_arrived = std::make_shared<libsync::Completion>();
  auto owned_completed = std::make_shared<libsync::Completion>();
  auto unallocated_completed = std::make_shared<libsync::Completion>();
  auto invalid_completed = std::make_shared<libsync::Completion>();
  auto owned_disconnected_before_reply = std::make_shared<std::atomic<bool>>(false);

  std::mutex disconnect_lock;
  std::optional<std::pair<uint8_t, FakeDevice::DisconnectEndpointCompleterAsync>> held_disconnect;

  auto cleanup = fit::defer([&] {
    dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
      env.dci().set_on_disconnect_endpoint_async(nullptr);
    });
    std::optional<std::pair<uint8_t, FakeDevice::DisconnectEndpointCompleterAsync>> to_reply;
    {
      std::scoped_lock lock(disconnect_lock);
      to_reply = std::move(held_disconnect);
      held_disconnect.reset();
    }
    if (to_reply.has_value()) {
      dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
        env.dci().CompleteDisconnectEndpoint(to_reply->first, std::move(to_reply->second));
      });
    }
  });

  // Hold DisconnectEndpoint in CompleteFunctionsTeardown() after endpoint_map_ is cleared so we
  // deterministically exercise the post-clear teardown waiter path.
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().clear_cancelled_endpoints();
    env.dci().clear_disconnected_endpoints();
    env.dci().set_on_disconnect_endpoint_async(
        [&, disconnect_arrived](uint8_t addr,
                                FakeDevice::DisconnectEndpointCompleterAsync completer) {
          if (addr == ep_addr) {
            std::scoped_lock lock(disconnect_lock);
            held_disconnect.emplace(addr, std::move(completer));
            disconnect_arrived->Signal();
          } else {
            completer.ReplySuccess();
          }
        });
  });

  auto peripheral_client_res = ConnectPeripheral();
  ASSERT_OK(peripheral_client_res);
  fidl::WireSharedClient<fperipheral::Device> peripheral_client(
      peripheral_client_res.value().TakeClientEnd(), bg_dispatcher);
  auto clear_completed = std::make_shared<libsync::Completion>();
  peripheral_client->ClearFunctions().ThenExactlyOnce(
      [clear_completed](fidl::WireUnownedResult<fperipheral::Device::ClearFunctions>& res) {
        EXPECT_TRUE(res.ok()) << res.FormatDescription();
        clear_completed->Signal();
      });

  disconnect_arrived->Wait();

  // An owned endpoint currently being torn down waits for the DCI disconnect to finish instead of
  // returning ZX_OK prematurely, while unallocated and invalid endpoints immediately return
  // ZX_ERR_NOT_FOUND.
  shared_function_client->DisconnectEndpoint(ep_addr).ThenExactlyOnce(
      [this, ep_addr, owned_completed, owned_disconnected_before_reply](
          fidl::WireUnownedResult<ffunction::UsbFunction::DisconnectEndpoint>& res) {
        EXPECT_TRUE(res.ok()) << res.FormatDescription();
        if (res.ok()) {
          EXPECT_OK(res.value());
        }
        bool dci_disconnected = false;
        dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
          const auto eps = env.dci().disconnected_endpoints();
          dci_disconnected = std::ranges::find(eps, ep_addr) != eps.end();
        });
        owned_disconnected_before_reply->store(dci_disconnected);
        owned_completed->Signal();
      });
  shared_function_client->DisconnectEndpoint(unallocated_ep_addr)
      .ThenExactlyOnce(
          [unallocated_completed](
              fidl::WireUnownedResult<ffunction::UsbFunction::DisconnectEndpoint>& res) {
            EXPECT_TRUE(res.ok()) << res.FormatDescription();
            if (res.ok()) {
              EXPECT_STATUS(res.value(), ZX_ERR_NOT_FOUND);
            }
            unallocated_completed->Signal();
          });
  shared_function_client->DisconnectEndpoint(static_cast<uint8_t>(ep_addr | 0x10u))
      .ThenExactlyOnce(
          [invalid_completed](
              fidl::WireUnownedResult<ffunction::UsbFunction::DisconnectEndpoint>& res) {
            EXPECT_TRUE(res.ok()) << res.FormatDescription();
            if (res.ok()) {
              EXPECT_STATUS(res.value(), ZX_ERR_NOT_FOUND);
            }
            invalid_completed->Signal();
          });

  // Waiting on these subsequent calls on the same FIFO channel barriers both `dut_dispatcher_` and
  // `bg_dispatcher`, proving the owned DisconnectEndpoint call was processed and parked.
  unallocated_completed->Wait();
  invalid_completed->Wait();
  EXPECT_FALSE(owned_completed->signaled());

  // Release DisconnectEndpoint so DisconnectEndpointForTeardown completes and unblocks the waiter.
  std::optional<std::pair<uint8_t, FakeDevice::DisconnectEndpointCompleterAsync>> to_reply;
  {
    std::scoped_lock lock(disconnect_lock);
    to_reply = std::move(held_disconnect);
    held_disconnect.reset();
  }
  ASSERT_TRUE(to_reply.has_value());
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().CompleteDisconnectEndpoint(to_reply->first, std::move(to_reply->second));
  });

  owned_completed->Wait();
  EXPECT_TRUE(owned_disconnected_before_reply->load());
  clear_completed->Wait();
  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    EXPECT_TRUE(env.dci().cancelled_endpoints().empty());
  });
}

TEST_F(UsbPeripheralFunctionTest, FunctionChannelCloseDisconnectsAllocatedEndpoints) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  auto endpoints = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
  auto external_ep = fidl::Endpoints<fendpoint::Endpoint>::Create();
  endpoints[0].direction = fdescriptor::wire::EndpointDirection::kOut;
  endpoints[0].ep_info = BulkEpInfo(arena);
  endpoints[0].max_packet_size = 512;
  endpoints[0].endpoint = std::move(external_ep.server);

  fidl::WireResult alloc_res =
      function_client->AllocResources(1, endpoints, fidl::VectorView<fidl::StringView>());
  ASSERT_TRUE(alloc_res.ok()) << alloc_res.FormatDescription();
  ASSERT_OK(alloc_res.value());
  ASSERT_EQ(alloc_res->value()->endpoint_addrs.size(), 1u);
  const uint8_t ep_addr = alloc_res->value()->endpoint_addrs[0];

  dut().RunInEnvironmentTypeContext([ep_addr](UsbPeripheralTestEnvironment& env) {
    EXPECT_TRUE(env.dci().has_endpoint(ep_addr));
    env.dci().clear_disconnected_endpoints();
  });

  // Closing the UsbFunction channel triggers ReleaseResources() without ClearFunctions().
  function_client = {};
  dut().runtime().RunUntil([&] {
    bool disconnected = false;
    dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
      disconnected = !env.dci().has_endpoint(ep_addr);
    });
    return disconnected;
  });

  dut().RunInEnvironmentTypeContext([ep_addr](UsbPeripheralTestEnvironment& env) {
    EXPECT_THAT(env.dci().disconnected_endpoints(), testing::ElementsAre(ep_addr));
    EXPECT_FALSE(env.dci().has_endpoint(ep_addr));
  });
  zx_signals_t observed = 0;
  EXPECT_OK(external_ep.client.channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(),
                                                  &observed));
  EXPECT_TRUE(observed & ZX_CHANNEL_PEER_CLOSED);
}

TEST_F(UsbPeripheralAllocationTest, AllocResourcesRollbackDisconnectsPreviouslyConnectedEndpoints) {
  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    env.dci().SetHardwareInfo({}, true);
    env.dci().set_fail_connect_addr(0x01);
    env.dci().clear_disconnected_endpoints();
    env.dci().clear_freed_endpoints();
  });

  StartDriverWithConfig(GetDriverConfig());

  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  auto function_client = std::move(function_client_result.value());

  fidl::Arena arena;
  auto endpoints = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 2);

  auto ep_endpoints1 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  endpoints[0].direction = fdescriptor::wire::EndpointDirection::kIn;
  endpoints[0].ep_info = BulkEpInfo(arena);
  endpoints[0].max_packet_size = 512;
  endpoints[0].endpoint = std::move(ep_endpoints1.server);

  auto ep_endpoints2 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  endpoints[1].direction = fdescriptor::wire::EndpointDirection::kOut;
  endpoints[1].ep_info = BulkEpInfo(arena);
  endpoints[1].max_packet_size = 512;
  endpoints[1].endpoint = std::move(ep_endpoints2.server);

  fidl::WireResult res = function_client->AllocResources(1, endpoints, {});
  ASSERT_TRUE(res.ok()) << res.FormatDescription();
  ASSERT_TRUE(res->is_error());
  EXPECT_EQ(res->error_value(), ZX_ERR_ALREADY_BOUND);

  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    EXPECT_THAT(env.dci().disconnected_endpoints(), testing::ElementsAre(uint8_t{0x81}));
    EXPECT_FALSE(env.dci().has_endpoint(0x81));
    EXPECT_THAT(env.dci().freed_endpoints(),
                testing::UnorderedElementsAre(uint8_t{0x81}, uint8_t{0x01}));
  });
  zx_signals_t observed = 0;
  EXPECT_OK(ep_endpoints1.client.channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(),
                                                    &observed));
  EXPECT_TRUE(observed & ZX_CHANNEL_PEER_CLOSED);
}

TEST_F(UsbPeripheralAllocationTest,
       ReleaseResourcesBlocksReallocAndClearFunctionsUntilTeardownCompletes) {
  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    env.dci().SetHardwareInfo({}, true);
    env.dci().set_reject_already_bound(true);
    env.dci().clear_disconnected_endpoints();
    env.dci().clear_freed_endpoints();
  });

  StartDriverWithConfig(GetDriverConfig());

  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  auto function_client = std::move(function_client_result.value());

  fidl::Arena arena;
  auto endpoints = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
  auto ep1 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  endpoints[0].direction = fdescriptor::wire::EndpointDirection::kOut;
  endpoints[0].ep_info = BulkEpInfo(arena);
  endpoints[0].max_packet_size = 512;
  endpoints[0].endpoint = std::move(ep1.server);

  fidl::WireResult alloc_res = function_client->AllocResources(1, endpoints, {});
  ASSERT_TRUE(alloc_res.ok()) << alloc_res.FormatDescription();
  ASSERT_OK(alloc_res.value());
  ASSERT_EQ(alloc_res->value()->endpoint_addrs.size(), 1u);
  const uint8_t ep_addr = alloc_res->value()->endpoint_addrs[0];

  auto bg_dispatcher = dut().runtime().StartBackgroundDispatcher()->async_dispatcher();
  std::mutex hold_lock;
  std::optional<std::pair<uint8_t, FakeDevice::DisconnectEndpointCompleterAsync>> held_disconnect;
  auto disconnect_arrived = std::make_shared<libsync::Completion>();
  auto cleanup = fit::defer([&] {
    dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
      env.dci().set_on_disconnect_endpoint_async(nullptr);
    });
    std::optional<std::pair<uint8_t, FakeDevice::DisconnectEndpointCompleterAsync>> pending;
    {
      std::scoped_lock lock(hold_lock);
      pending = std::move(held_disconnect);
      held_disconnect.reset();
    }
    if (pending.has_value()) {
      dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
        env.dci().CompleteDisconnectEndpoint(pending->first, std::move(pending->second));
      });
    }
  });

  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().set_on_disconnect_endpoint_async(
        [&](uint8_t addr, FakeDevice::DisconnectEndpointCompleterAsync completer) {
          std::scoped_lock lock(hold_lock);
          held_disconnect.emplace(addr, std::move(completer));
          disconnect_arrived->Signal();
        });
  });

  // Closing the function channel triggers ReleaseResources() -> DisconnectEndpoint -> FreeEndpoint.
  function_client = {};
  disconnect_arrived->Wait();

  // Reconnect and immediately call AllocResources() while ReleaseResources() teardown is in flight.
  zx::result function_client2_res = ConnectFunction();
  ASSERT_OK(function_client2_res);
  fidl::WireSharedClient<ffunction::UsbFunction> function_client2(
      function_client2_res.value().TakeClientEnd(), bg_dispatcher);

  auto ep2 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  auto endpoints2 = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
  endpoints2[0].direction = fdescriptor::wire::EndpointDirection::kOut;
  endpoints2[0].ep_info = BulkEpInfo(arena);
  endpoints2[0].max_packet_size = 512;
  endpoints2[0].endpoint = std::move(ep2.server);

  auto realloc_completed = std::make_shared<libsync::Completion>();
  auto realloc_ep_addr = std::make_shared<std::atomic<uint8_t>>(0);
  function_client2->AllocResources(1, endpoints2, {})
      .ThenExactlyOnce([realloc_completed, realloc_ep_addr](
                           fidl::WireUnownedResult<ffunction::UsbFunction::AllocResources>& res) {
        EXPECT_TRUE(res.ok()) << res.FormatDescription();
        if (res.ok()) {
          EXPECT_OK(res.value());
          if (res->is_ok() && !res->value()->endpoint_addrs.empty()) {
            realloc_ep_addr->store(res->value()->endpoint_addrs[0]);
          }
        }
        realloc_completed->Signal();
      });

  // Barrier against `dut_dispatcher_` and `bg_dispatcher` on the same FIFO channel. Because
  // ReleaseResources() leaves `owner_function` unset, DisconnectEndpoint on the prior address
  // returns ZX_ERR_NOT_FOUND immediately for the reconnecting client.
  auto barrier_done = std::make_shared<libsync::Completion>();
  function_client2->DisconnectEndpoint(ep_addr).ThenExactlyOnce(
      [barrier_done](fidl::WireUnownedResult<ffunction::UsbFunction::DisconnectEndpoint>& res) {
        EXPECT_TRUE(res.ok()) << res.FormatDescription();
        if (res.ok()) {
          EXPECT_STATUS(res.value(), ZX_ERR_NOT_FOUND);
        }
        barrier_done->Signal();
      });
  barrier_done->Wait();
  EXPECT_FALSE(realloc_completed->signaled());
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { EXPECT_TRUE(env.dci().freed_endpoints().empty()); });

  // Release the held DisconnectEndpoint; FreeEndpoint must finish before AllocResources proceeds.
  std::optional<std::pair<uint8_t, FakeDevice::DisconnectEndpointCompleterAsync>> pending1;
  {
    std::scoped_lock lock(hold_lock);
    pending1 = std::move(held_disconnect);
    held_disconnect.reset();
    disconnect_arrived->Reset();
  }
  ASSERT_TRUE(pending1.has_value());
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().CompleteDisconnectEndpoint(pending1->first, std::move(pending1->second));
  });

  realloc_completed->Wait();
  const uint8_t ep2_addr = realloc_ep_addr->load();
  ASSERT_NE(ep2_addr, 0u);
  dut().RunInEnvironmentTypeContext([ep_addr](UsbPeripheralTestEnvironment& env) {
    EXPECT_THAT(env.dci().freed_endpoints(), testing::ElementsAre(ep_addr));
  });

  // Now close function_client2 while ClearFunctions() runs; ClearFunctions() must wait until the
  // in-flight ReleaseResources() DisconnectEndpoint + FreeEndpoint finishes.
  function_client2 = {};
  disconnect_arrived->Wait();

  auto peripheral_res = ConnectPeripheral();
  ASSERT_OK(peripheral_res);
  fidl::WireSharedClient<fperipheral::Device> peripheral_client(
      peripheral_res.value().TakeClientEnd(), bg_dispatcher);
  auto clear_completed = std::make_shared<libsync::Completion>();
  peripheral_client->ClearFunctions().ThenExactlyOnce(
      [clear_completed](fidl::WireUnownedResult<fperipheral::Device::ClearFunctions>& res) {
        EXPECT_TRUE(res.ok()) << res.FormatDescription();
        clear_completed->Signal();
      });

  // Wait until ClearFunctions() transitions state and reaches CompleteFunctionsTeardown() (which
  // clears configurations_ and parks behind pending_endpoint_teardowns_), barriering both
  // `dut_dispatcher_` and `peripheral_client`'s FIFO channel.
  WaitUntilState(UsbPeripheral::DeviceState::kClearingFunctions);
  dut().runtime().RunUntil([&] {
    auto cfg_done = std::make_shared<libsync::Completion>();
    auto cfg_cleared = std::make_shared<std::atomic<bool>>(false);
    peripheral_client->GetConfiguration().ThenExactlyOnce(
        [cfg_done,
         cfg_cleared](fidl::WireUnownedResult<fperipheral::Device::GetConfiguration>& res) {
          if (res.ok() && res->is_ok() && res->value()->config_descriptors.empty() &&
              res->value()->device_desc.b_num_configurations == 0) {
            cfg_cleared->store(true);
          }
          cfg_done->Signal();
        });
    cfg_done->Wait();
    return cfg_cleared->load();
  });
  EXPECT_FALSE(clear_completed->signaled());

  std::optional<std::pair<uint8_t, FakeDevice::DisconnectEndpointCompleterAsync>> pending2;
  {
    std::scoped_lock lock(hold_lock);
    pending2 = std::move(held_disconnect);
    held_disconnect.reset();
  }
  ASSERT_TRUE(pending2.has_value());
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().CompleteDisconnectEndpoint(pending2->first, std::move(pending2->second));
  });

  clear_completed->Wait();
  dut().RunInEnvironmentTypeContext([ep_addr, ep2_addr](UsbPeripheralTestEnvironment& env) {
    EXPECT_THAT(env.dci().freed_endpoints(), testing::ElementsAre(ep_addr, ep2_addr));
  });
}

TEST_F(UsbPeripheralAllocationTest, ClearFunctionsFreesEndpointsWithDynamicSizingEnabled) {
  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    env.dci().SetHardwareInfo({}, true);
    env.dci().set_reject_already_bound(true);
    env.dci().clear_disconnected_endpoints();
    env.dci().clear_freed_endpoints();
  });

  StartDriverWithConfig(GetDriverConfig());

  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  auto function_client = std::move(function_client_result.value());

  fidl::Arena arena;
  auto endpoints = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 2);
  auto ep_in = fidl::Endpoints<fendpoint::Endpoint>::Create();
  endpoints[0].direction = fdescriptor::wire::EndpointDirection::kIn;
  endpoints[0].ep_info = BulkEpInfo(arena);
  endpoints[0].max_packet_size = 512;
  endpoints[0].endpoint = std::move(ep_in.server);

  auto ep_out = fidl::Endpoints<fendpoint::Endpoint>::Create();
  endpoints[1].direction = fdescriptor::wire::EndpointDirection::kOut;
  endpoints[1].ep_info = BulkEpInfo(arena);
  endpoints[1].max_packet_size = 512;
  endpoints[1].endpoint = std::move(ep_out.server);

  fidl::WireResult alloc_res = function_client->AllocResources(1, endpoints, {});
  ASSERT_TRUE(alloc_res.ok()) << alloc_res.FormatDescription();
  ASSERT_OK(alloc_res.value());
  ASSERT_EQ(alloc_res->value()->endpoint_addrs.size(), 2u);
  const uint8_t in_addr = alloc_res->value()->endpoint_addrs[0];
  const uint8_t out_addr = alloc_res->value()->endpoint_addrs[1];

  zx::result peripheral_res = ConnectPeripheral();
  ASSERT_OK(peripheral_res);
  fidl::WireResult clear_res = peripheral_res.value()->ClearFunctions();
  ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();
  ExpectState(UsbPeripheral::DeviceState::kNoConfiguration);

  dut().RunInEnvironmentTypeContext([in_addr, out_addr](UsbPeripheralTestEnvironment& env) {
    EXPECT_THAT(env.dci().disconnected_endpoints(),
                testing::UnorderedElementsAre(in_addr, out_addr));
    EXPECT_THAT(env.dci().freed_endpoints(), testing::UnorderedElementsAre(in_addr, out_addr));
    EXPECT_FALSE(env.dci().has_endpoint(in_addr));
    EXPECT_FALSE(env.dci().has_endpoint(out_addr));
  });
  for (auto* ch : {&ep_in.client.channel(), &ep_out.client.channel()}) {
    zx_signals_t observed = 0;
    EXPECT_OK(ch->wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(), &observed));
    EXPECT_TRUE(observed & ZX_CHANNEL_PEER_CLOSED);
  }
}

TEST_F(UsbPeripheralDualFunctionTest,
       SiblingFunctionDisconnectEndpointReturnsNotFoundDuringTeardown) {
  zx::result fn0_res = ConnectFunction("function-000");
  ASSERT_OK(fn0_res);
  auto fn0_sync = std::move(fn0_res.value());

  zx::result fn1_res = ConnectFunction("function-001");
  ASSERT_OK(fn1_res);
  auto fn1_sync = std::move(fn1_res.value());

  fidl::Arena arena;
  auto make_ep = [&] {
    auto eps = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
    eps[0].direction = fdescriptor::wire::EndpointDirection::kOut;
    eps[0].ep_info = BulkEpInfo(arena);
    eps[0].max_packet_size = 512;
    return eps;
  };
  fidl::WireResult alloc0 = fn0_sync->AllocResources(1, make_ep(), {});
  ASSERT_TRUE(alloc0.ok()) << alloc0.FormatDescription();
  ASSERT_OK(alloc0.value());
  const uint8_t ep0 = alloc0->value()->endpoint_addrs[0];

  fidl::WireResult alloc1 = fn1_sync->AllocResources(1, make_ep(), {});
  ASSERT_TRUE(alloc1.ok()) << alloc1.FormatDescription();
  ASSERT_OK(alloc1.value());
  const uint8_t ep1 = alloc1->value()->endpoint_addrs[0];
  ASSERT_NE(ep0, ep1);

  auto bg_dispatcher = dut().runtime().StartBackgroundDispatcher()->async_dispatcher();
  fidl::WireSharedClient<ffunction::UsbFunction> fn0(fn0_sync.TakeClientEnd(), bg_dispatcher);
  fidl::WireSharedClient<ffunction::UsbFunction> fn1(fn1_sync.TakeClientEnd(), bg_dispatcher);

  std::mutex lock;
  std::optional<FakeDevice::DisconnectEndpointCompleterAsync> held_ep0;
  std::optional<FakeDevice::DisconnectEndpointCompleterAsync> held_ep1;
  auto both_arrived = std::make_shared<libsync::Completion>();

  auto cleanup = fit::defer([&] {
    dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
      env.dci().set_on_disconnect_endpoint_async(nullptr);
    });
    std::optional<FakeDevice::DisconnectEndpointCompleterAsync> c0, c1;
    {
      std::scoped_lock guard(lock);
      c0 = std::move(held_ep0);
      c1 = std::move(held_ep1);
      held_ep0.reset();
      held_ep1.reset();
    }
    dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
      if (c0.has_value()) {
        env.dci().CompleteDisconnectEndpoint(ep0, std::move(*c0));
      }
      if (c1.has_value()) {
        env.dci().CompleteDisconnectEndpoint(ep1, std::move(*c1));
      }
    });
  });

  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().set_on_disconnect_endpoint_async(
        [&, both_arrived](uint8_t addr, FakeDevice::DisconnectEndpointCompleterAsync completer) {
          std::scoped_lock guard(lock);
          if (addr == ep0) {
            held_ep0.emplace(std::move(completer));
          } else if (addr == ep1) {
            held_ep1.emplace(std::move(completer));
          } else {
            completer.ReplySuccess();
            return;
          }
          if (held_ep0.has_value() && held_ep1.has_value()) {
            both_arrived->Signal();
          }
        });
  });

  zx::result peripheral_res = ConnectPeripheral();
  ASSERT_OK(peripheral_res);
  fidl::WireSharedClient<fperipheral::Device> peripheral(peripheral_res.value().TakeClientEnd(),
                                                         bg_dispatcher);
  auto clear_completed = std::make_shared<libsync::Completion>();
  peripheral->ClearFunctions().ThenExactlyOnce(
      [clear_completed](fidl::WireUnownedResult<fperipheral::Device::ClearFunctions>& res) {
        EXPECT_TRUE(res.ok()) << res.FormatDescription();
        clear_completed->Signal();
      });

  both_arrived->Wait();

  // While ep0 is kDisconnecting for function-000, sibling function-001 must get ZX_ERR_NOT_FOUND.
  auto sibling_while_disconnecting = std::make_shared<libsync::Completion>();
  fn1->DisconnectEndpoint(ep0).ThenExactlyOnce(
      [sibling_while_disconnecting](
          fidl::WireUnownedResult<ffunction::UsbFunction::DisconnectEndpoint>& res) {
        EXPECT_TRUE(res.ok()) << res.FormatDescription();
        if (res.ok()) {
          EXPECT_STATUS(res.value(), ZX_ERR_NOT_FOUND);
        }
        sibling_while_disconnecting->Signal();
      });
  sibling_while_disconnecting->Wait();

  // Release ep0 so it transitions to kDisconnected while ep1 keeps teardown open.
  std::optional<FakeDevice::DisconnectEndpointCompleterAsync> c0;
  {
    std::scoped_lock guard(lock);
    c0 = std::move(held_ep0);
    held_ep0.reset();
  }
  ASSERT_TRUE(c0.has_value());
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().CompleteDisconnectEndpoint(ep0, std::move(*c0));
  });

  // Owner function-000 sees idempotent ZX_OK for ep0; sibling function-001 still gets
  // ZX_ERR_NOT_FOUND.
  auto owner_after_disconnect = std::make_shared<libsync::Completion>();
  fn0->DisconnectEndpoint(ep0).ThenExactlyOnce(
      [owner_after_disconnect](
          fidl::WireUnownedResult<ffunction::UsbFunction::DisconnectEndpoint>& res) {
        EXPECT_TRUE(res.ok()) << res.FormatDescription();
        if (res.ok()) {
          EXPECT_OK(res.value());
        }
        owner_after_disconnect->Signal();
      });
  owner_after_disconnect->Wait();

  auto sibling_after_disconnect = std::make_shared<libsync::Completion>();
  fn1->DisconnectEndpoint(ep0).ThenExactlyOnce(
      [sibling_after_disconnect](
          fidl::WireUnownedResult<ffunction::UsbFunction::DisconnectEndpoint>& res) {
        EXPECT_TRUE(res.ok()) << res.FormatDescription();
        if (res.ok()) {
          EXPECT_STATUS(res.value(), ZX_ERR_NOT_FOUND);
        }
        sibling_after_disconnect->Signal();
      });
  sibling_after_disconnect->Wait();

  // Release ep1 so ClearFunctions() completes.
  std::optional<FakeDevice::DisconnectEndpointCompleterAsync> c1;
  {
    std::scoped_lock guard(lock);
    c1 = std::move(held_ep1);
    held_ep1.reset();
  }
  ASSERT_TRUE(c1.has_value());
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().CompleteDisconnectEndpoint(ep1, std::move(*c1));
  });
  clear_completed->Wait();
}

TEST_F(UsbPeripheralFunctionTest, DisconnectEndpointWaiterPropagatesNotSupportedDuringTeardown) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  zx::result<uint8_t> ep_addr_result = ConfigureDefaultFunction(function_client, arena);
  ASSERT_OK(ep_addr_result);
  const uint8_t ep_addr = ep_addr_result.value();
  const uint8_t unallocated_ep_addr = static_cast<uint8_t>(ep_addr ^ 0x80u);

  auto bg_dispatcher = dut().runtime().StartBackgroundDispatcher()->async_dispatcher();
  fidl::WireSharedClient<ffunction::UsbFunction> shared_function(function_client.TakeClientEnd(),
                                                                 bg_dispatcher);

  std::mutex lock;
  std::optional<FakeDevice::DisconnectEndpointCompleterAsync> held_disconnect;
  auto disconnect_arrived = std::make_shared<libsync::Completion>();
  auto cleanup = fit::defer([&] {
    dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
      env.dci().set_on_disconnect_endpoint_async(nullptr);
    });
    std::optional<FakeDevice::DisconnectEndpointCompleterAsync> pending;
    {
      std::scoped_lock guard(lock);
      pending = std::move(held_disconnect);
      held_disconnect.reset();
    }
    if (pending.has_value()) {
      pending->ReplyError(ZX_ERR_NOT_SUPPORTED);
    }
  });

  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().clear_cancelled_endpoints();
    env.dci().set_on_disconnect_endpoint_async(
        [&, disconnect_arrived](uint8_t addr,
                                FakeDevice::DisconnectEndpointCompleterAsync completer) {
          if (addr == ep_addr) {
            std::scoped_lock guard(lock);
            held_disconnect.emplace(std::move(completer));
            disconnect_arrived->Signal();
          } else {
            completer.ReplySuccess();
          }
        });
  });

  zx::result peripheral_res = ConnectPeripheral();
  ASSERT_OK(peripheral_res);
  fidl::WireSharedClient<fperipheral::Device> peripheral(peripheral_res.value().TakeClientEnd(),
                                                         bg_dispatcher);
  auto clear_completed = std::make_shared<libsync::Completion>();
  peripheral->ClearFunctions().ThenExactlyOnce(
      [clear_completed](fidl::WireUnownedResult<fperipheral::Device::ClearFunctions>& res) {
        EXPECT_TRUE(res.ok()) << res.FormatDescription();
        clear_completed->Signal();
      });

  disconnect_arrived->Wait();

  auto waiter_done = std::make_shared<libsync::Completion>();
  auto cancelled_before_reply = std::make_shared<std::atomic<bool>>(false);
  shared_function->DisconnectEndpoint(ep_addr).ThenExactlyOnce(
      [this, ep_addr, waiter_done, cancelled_before_reply](
          fidl::WireUnownedResult<ffunction::UsbFunction::DisconnectEndpoint>& res) {
        EXPECT_TRUE(res.ok()) << res.FormatDescription();
        if (res.ok()) {
          EXPECT_STATUS(res.value(), ZX_ERR_NOT_SUPPORTED);
        }
        bool cancelled = false;
        dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
          const auto eps = env.dci().cancelled_endpoints();
          cancelled = std::ranges::find(eps, ep_addr) != eps.end();
        });
        cancelled_before_reply->store(cancelled);
        waiter_done->Signal();
      });

  // FIFO channel barrier proving the waiter is parked on `dut_dispatcher_`.
  auto barrier_done = std::make_shared<libsync::Completion>();
  shared_function->DisconnectEndpoint(unallocated_ep_addr)
      .ThenExactlyOnce(
          [barrier_done](fidl::WireUnownedResult<ffunction::UsbFunction::DisconnectEndpoint>& res) {
            EXPECT_TRUE(res.ok()) << res.FormatDescription();
            if (res.ok()) {
              EXPECT_STATUS(res.value(), ZX_ERR_NOT_FOUND);
            }
            barrier_done->Signal();
          });
  barrier_done->Wait();
  EXPECT_FALSE(waiter_done->signaled());

  // Complete DisconnectEndpoint with ZX_ERR_NOT_SUPPORTED; CancelAll fallback must run before the
  // waiter wakes with ZX_ERR_NOT_SUPPORTED.
  std::optional<FakeDevice::DisconnectEndpointCompleterAsync> pending;
  {
    std::scoped_lock guard(lock);
    pending = std::move(held_disconnect);
    held_disconnect.reset();
  }
  ASSERT_TRUE(pending.has_value());
  pending->ReplyError(ZX_ERR_NOT_SUPPORTED);

  waiter_done->Wait();
  EXPECT_TRUE(cancelled_before_reply->load());
  clear_completed->Wait();
}

TEST_F(UsbPeripheralFunctionTest, DisconnectEndpointWaiterPropagatesCanceledDuringTeardown) {
  zx::result function_client_result = ConnectFunction();
  ASSERT_OK(function_client_result);
  fidl::WireSyncClient<ffunction::UsbFunction> function_client =
      std::move(function_client_result.value());

  fidl::Arena arena;
  zx::result<uint8_t> ep_addr_result = ConfigureDefaultFunction(function_client, arena);
  ASSERT_OK(ep_addr_result);
  const uint8_t ep_addr = ep_addr_result.value();
  const uint8_t unallocated_ep_addr = static_cast<uint8_t>(ep_addr ^ 0x80u);

  auto bg_dispatcher = dut().runtime().StartBackgroundDispatcher()->async_dispatcher();
  fidl::WireSharedClient<ffunction::UsbFunction> shared_function(function_client.TakeClientEnd(),
                                                                 bg_dispatcher);

  std::mutex lock;
  std::optional<FakeDevice::DisconnectEndpointCompleterAsync> held_disconnect;
  auto disconnect_arrived = std::make_shared<libsync::Completion>();
  auto cleanup = fit::defer([&] {
    dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
      env.dci().set_on_disconnect_endpoint_async(nullptr);
    });
    std::optional<FakeDevice::DisconnectEndpointCompleterAsync> pending;
    {
      std::scoped_lock guard(lock);
      pending = std::move(held_disconnect);
      held_disconnect.reset();
    }
    if (pending.has_value()) {
      pending->ReplyError(ZX_ERR_CANCELED);
    }
  });

  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().clear_cancelled_endpoints();
    env.dci().set_on_disconnect_endpoint_async(
        [&, disconnect_arrived](uint8_t addr,
                                FakeDevice::DisconnectEndpointCompleterAsync completer) {
          if (addr == ep_addr) {
            std::scoped_lock guard(lock);
            held_disconnect.emplace(std::move(completer));
            disconnect_arrived->Signal();
          } else {
            completer.ReplySuccess();
          }
        });
  });

  zx::result peripheral_res = ConnectPeripheral();
  ASSERT_OK(peripheral_res);
  fidl::WireSharedClient<fperipheral::Device> peripheral(peripheral_res.value().TakeClientEnd(),
                                                         bg_dispatcher);
  auto clear_completed = std::make_shared<libsync::Completion>();
  peripheral->ClearFunctions().ThenExactlyOnce(
      [clear_completed](fidl::WireUnownedResult<fperipheral::Device::ClearFunctions>& res) {
        EXPECT_TRUE(res.ok()) << res.FormatDescription();
        clear_completed->Signal();
      });

  disconnect_arrived->Wait();

  auto waiter_done = std::make_shared<libsync::Completion>();
  shared_function->DisconnectEndpoint(ep_addr).ThenExactlyOnce(
      [waiter_done](fidl::WireUnownedResult<ffunction::UsbFunction::DisconnectEndpoint>& res) {
        EXPECT_TRUE(res.ok()) << res.FormatDescription();
        if (res.ok()) {
          EXPECT_STATUS(res.value(), ZX_ERR_CANCELED);
        }
        waiter_done->Signal();
      });

  auto barrier_done = std::make_shared<libsync::Completion>();
  shared_function->DisconnectEndpoint(unallocated_ep_addr)
      .ThenExactlyOnce(
          [barrier_done](fidl::WireUnownedResult<ffunction::UsbFunction::DisconnectEndpoint>& res) {
            EXPECT_TRUE(res.ok()) << res.FormatDescription();
            if (res.ok()) {
              EXPECT_STATUS(res.value(), ZX_ERR_NOT_FOUND);
            }
            barrier_done->Signal();
          });
  barrier_done->Wait();
  EXPECT_FALSE(waiter_done->signaled());

  std::optional<FakeDevice::DisconnectEndpointCompleterAsync> pending;
  {
    std::scoped_lock guard(lock);
    pending = std::move(held_disconnect);
    held_disconnect.reset();
  }
  ASSERT_TRUE(pending.has_value());
  pending->ReplyError(ZX_ERR_CANCELED);

  waiter_done->Wait();
  clear_completed->Wait();
  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    EXPECT_TRUE(env.dci().cancelled_endpoints().empty());
  });
}

TEST_F(UsbPeripheralDualFunctionTest,
       ReleaseResourcesLeavesOwnerUnsetForReconnectingClientWhileSiblingActive) {
  zx::result fn0_res = ConnectFunction("function-000");
  ASSERT_OK(fn0_res);
  auto fn0 = std::move(fn0_res.value());

  zx::result fn1_res = ConnectFunction("function-001");
  ASSERT_OK(fn1_res);
  auto fn1 = std::move(fn1_res.value());

  fidl::Arena arena;
  auto ep0_req = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
  auto ep0_ch = fidl::Endpoints<fendpoint::Endpoint>::Create();
  ep0_req[0].direction = fdescriptor::wire::EndpointDirection::kOut;
  ep0_req[0].ep_info = BulkEpInfo(arena);
  ep0_req[0].max_packet_size = 512;
  ep0_req[0].endpoint = std::move(ep0_ch.server);

  fidl::WireResult alloc0 = fn0->AllocResources(1, ep0_req, {});
  ASSERT_TRUE(alloc0.ok()) << alloc0.FormatDescription();
  ASSERT_OK(alloc0.value());
  const uint8_t ep0 = alloc0->value()->endpoint_addrs[0];

  // Closing function-000's client triggers ReleaseResources() while function-001 keeps the
  // configuration active (so CheckAllFunctionsCleared() does not run).
  fn0 = {};
  dut().runtime().RunUntil([&] {
    bool disconnected = false;
    dut().RunInEnvironmentTypeContext(
        [&](UsbPeripheralTestEnvironment& env) { disconnected = !env.dci().has_endpoint(ep0); });
    return disconnected;
  });

  // A new client reconnecting to function-000 must receive ZX_ERR_NOT_FOUND for the prior address.
  zx::result fn0_reconnected_res = ConnectFunction("function-000");
  ASSERT_OK(fn0_reconnected_res);
  fidl::WireResult disc_res = fn0_reconnected_res.value()->DisconnectEndpoint(ep0);
  ASSERT_TRUE(disc_res.ok()) << disc_res.FormatDescription();
  EXPECT_STATUS(disc_res.value(), ZX_ERR_NOT_FOUND);
}

TEST_F(UsbPeripheralAllocationTest,
       AllocResourcesRollbackBlocksSiblingAllocUntilTeardownCompletes) {
  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    env.dci().SetHardwareInfo({}, true);
    env.dci().set_reject_already_bound(true);
    env.dci().set_fail_connect_addr(0x01);
    env.dci().clear_disconnected_endpoints();
    env.dci().clear_freed_endpoints();
  });

  usb_peripheral_config::Config config;
  config.functions() = {"test", "cdc"};
  StartDriverWithConfig(config);

  zx::result fn0_res = ConnectFunction("function-000");
  ASSERT_OK(fn0_res);
  zx::result fn1_res = ConnectFunction("function-001");
  ASSERT_OK(fn1_res);

  auto bg_dispatcher = dut().runtime().StartBackgroundDispatcher()->async_dispatcher();
  fidl::WireSharedClient<ffunction::UsbFunction> fn0(fn0_res.value().TakeClientEnd(),
                                                     bg_dispatcher);
  fidl::WireSharedClient<ffunction::UsbFunction> fn1(fn1_res.value().TakeClientEnd(),
                                                     bg_dispatcher);

  std::mutex hold_lock;
  std::optional<std::pair<uint8_t, FakeDevice::DisconnectEndpointCompleterAsync>> held_disconnect;
  auto disconnect_arrived = std::make_shared<libsync::Completion>();
  auto cleanup = fit::defer([&] {
    dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
      env.dci().set_on_disconnect_endpoint_async(nullptr);
      env.dci().set_fail_connect_addr(std::nullopt);
    });
    std::optional<std::pair<uint8_t, FakeDevice::DisconnectEndpointCompleterAsync>> pending;
    {
      std::scoped_lock guard(hold_lock);
      pending = std::move(held_disconnect);
      held_disconnect.reset();
    }
    if (pending.has_value()) {
      dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
        env.dci().CompleteDisconnectEndpoint(pending->first, std::move(pending->second));
      });
    }
  });

  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().set_on_disconnect_endpoint_async(
        [&](uint8_t addr, FakeDevice::DisconnectEndpointCompleterAsync completer) {
          std::scoped_lock guard(hold_lock);
          held_disconnect.emplace(addr, std::move(completer));
          disconnect_arrived->Signal();
        });
  });

  fidl::Arena arena;
  auto fn0_eps = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 2);
  auto fn0_ep0 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  fn0_eps[0].direction = fdescriptor::wire::EndpointDirection::kIn;
  fn0_eps[0].ep_info = BulkEpInfo(arena);
  fn0_eps[0].max_packet_size = 512;
  fn0_eps[0].endpoint = std::move(fn0_ep0.server);

  auto fn0_ep1 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  fn0_eps[1].direction = fdescriptor::wire::EndpointDirection::kOut;
  fn0_eps[1].ep_info = BulkEpInfo(arena);
  fn0_eps[1].max_packet_size = 512;
  fn0_eps[1].endpoint = std::move(fn0_ep1.server);

  auto fn0_done = std::make_shared<libsync::Completion>();
  fn0->AllocResources(1, fn0_eps, {})
      .ThenExactlyOnce(
          [fn0_done](fidl::WireUnownedResult<ffunction::UsbFunction::AllocResources>& res) {
            EXPECT_TRUE(res.ok()) << res.FormatDescription();
            if (res.ok()) {
              ASSERT_TRUE(res->is_error());
              EXPECT_EQ(res->error_value(), ZX_ERR_ALREADY_BOUND);
            }
            fn0_done->Signal();
          });

  // ConnectToEndpoint(0x01) fails, triggering RollbackAllocations() -> DisconnectEndpoint(0x81).
  disconnect_arrived->Wait();

  // Clear fail_connect_addr so sibling function-001 succeeds once rollback finishes.
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().set_fail_connect_addr(std::nullopt); });

  auto fn1_eps = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
  auto fn1_ep0 = fidl::Endpoints<fendpoint::Endpoint>::Create();
  fn1_eps[0].direction = fdescriptor::wire::EndpointDirection::kIn;
  fn1_eps[0].ep_info = BulkEpInfo(arena);
  fn1_eps[0].max_packet_size = 512;
  fn1_eps[0].endpoint = std::move(fn1_ep0.server);

  auto fn1_done = std::make_shared<libsync::Completion>();
  fn1->AllocResources(1, fn1_eps, {})
      .ThenExactlyOnce(
          [fn1_done](fidl::WireUnownedResult<ffunction::UsbFunction::AllocResources>& res) {
            EXPECT_TRUE(res.ok()) << res.FormatDescription();
            if (res.ok()) {
              EXPECT_OK(res.value());
            }
            fn1_done->Signal();
          });

  // Barrier against `dut_dispatcher_` and `bg_dispatcher` on function-001's FIFO channel.
  auto barrier_done = std::make_shared<libsync::Completion>();
  fn1->DisconnectEndpoint(0x81).ThenExactlyOnce(
      [barrier_done](fidl::WireUnownedResult<ffunction::UsbFunction::DisconnectEndpoint>& res) {
        EXPECT_TRUE(res.ok()) << res.FormatDescription();
        if (res.ok()) {
          EXPECT_STATUS(res.value(), ZX_ERR_NOT_FOUND);
        }
        barrier_done->Signal();
      });
  barrier_done->Wait();
  EXPECT_FALSE(fn0_done->signaled());
  EXPECT_FALSE(fn1_done->signaled());

  std::optional<std::pair<uint8_t, FakeDevice::DisconnectEndpointCompleterAsync>> pending;
  {
    std::scoped_lock guard(hold_lock);
    pending = std::move(held_disconnect);
    held_disconnect.reset();
  }
  ASSERT_TRUE(pending.has_value());
  EXPECT_EQ(pending->first, 0x81u);
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().CompleteDisconnectEndpoint(pending->first, std::move(pending->second));
  });

  fn0_done->Wait();
  fn1_done->Wait();
  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    EXPECT_THAT(env.dci().disconnected_endpoints(), testing::ElementsAre(uint8_t{0x81}));
    EXPECT_THAT(env.dci().freed_endpoints(),
                testing::UnorderedElementsAre(uint8_t{0x81}, uint8_t{0x01}));
  });
}

}  // namespace
}  // namespace usb_peripheral::test
