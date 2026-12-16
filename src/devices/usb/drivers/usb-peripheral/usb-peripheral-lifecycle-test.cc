// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/async/cpp/task.h>
#include <lib/component/incoming/cpp/service.h>
#include <lib/driver/metadata/cpp/metadata.h>
#include <lib/fdio/directory.h>
#include <lib/fit/defer.h>

#include <atomic>
#include <future>

#include "src/devices/usb/drivers/usb-peripheral/config-parser.h"
#include "src/devices/usb/drivers/usb-peripheral/usb-peripheral-test-harness.h"

namespace usb_peripheral::test {
namespace {

class UsbPeripheralTestHelper {
 public:
  static size_t active_functions_count(const UsbPeripheral& peripheral) {
    return peripheral.active_functions_count();
  }
  static void DecrementActiveFunctions(UsbPeripheral& peripheral, uint64_t config_generation) {
    peripheral.DecrementActiveFunctions(config_generation);
  }
  static void FunctionCleared(UsbPeripheral& peripheral, size_t function_index,
                              uint64_t config_generation) {
    peripheral.FunctionCleared(function_index, config_generation);
  }
};

void ExpectUsbSerialDescriptor(fidl::WireSyncClient<fdci::UsbDciInterface>& dci,
                               std::string_view expected) {
  fdescriptor::wire::UsbSetup setup = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestIn,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
      .w_value = usb_descriptor_w_value(fdescriptor::DescriptorType::kString, 3),
      .w_index = 0,
      .w_length = 256,
  };
  fidl::Arena arena;
  auto result = dci.buffer(arena)->Control(setup, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(result.ok()) << result.FormatDescription();
  ASSERT_TRUE(result->is_ok());

  std::string decoded;
  const auto& raw = result.value()->read;
  for (size_t i = 2; i + 1 < raw.size(); i += 2) {
    decoded.push_back(static_cast<char>(raw[i]));
  }
  EXPECT_EQ(decoded, expected);
}

TEST_F(ManagedUsbPeripheralTest, AddsCorrectSerialNumberMetadata) {
  fdescriptor::wire::UsbSetup setup;
  setup.w_length = 256;
  setup.w_value = usb_descriptor_w_value(fdescriptor::DescriptorType::kString, 3);
  setup.bm_request_type = fdescriptor::kStandardDeviceRequestIn;
  setup.b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor);

  fidl::Arena arena;
  std::vector<uint8_t> unused;
  auto result =
      dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));

  ASSERT_TRUE(result->is_ok());

  auto& serial = result.value()->read;

  EXPECT_EQ(serial[0], (kSerialNumber.size() + 1) * 2);
  EXPECT_EQ(serial[1], fdescriptor::DescriptorType::kString);
  for (size_t i = 0; i < kSerialNumber.size(); i++) {
    EXPECT_EQ(serial[2 + (i * 2)], kSerialNumber[i]);
  }
}

TEST_F(ManagedUsbPeripheralTest, WorksWithVendorSpecificCommandWhenConfigurationIsZero) {
  fdescriptor::wire::UsbSetup setup;
  setup.w_length = 256;
  setup.w_value = usb_descriptor_w_value(fdescriptor::DescriptorType::kString, 3);
  setup.bm_request_type = fdescriptor::EndpointDirection::kIn |
                          fdescriptor::RequestRecipient::kDevice |
                          fdescriptor::RequestType::kVendor;
  setup.b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor);

  fidl::Arena arena;
  std::vector<uint8_t> unused;
  auto result =
      dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));
  ASSERT_TRUE(result->is_error());
  ASSERT_EQ(ZX_ERR_BAD_STATE, result->error_value());
}

TEST_F(ManagedUsbPeripheralTest, BosDescriptorVersionHandling) {
  fdescriptor::wire::UsbSetup setup;
  setup.w_length = sizeof(usb_bos_descriptor_t);
  setup.w_value = usb_descriptor_w_value(fdescriptor::DescriptorType::kBos);
  setup.bm_request_type = fdescriptor::kStandardDeviceRequestIn;
  setup.b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor);

  uint16_t orig_bcd_usb = 0;
  this->dut().RunInDriverContext(
      [&](UsbPeripheral& driver) { orig_bcd_usb = le16toh(driver.device_desc().bcd_usb); });
  auto restore_bcd_usb = fit::defer([this, orig_bcd_usb]() {
    this->dut().RunInDriverContext(
        [orig_bcd_usb](UsbPeripheral& driver) { driver.SetBcdUsbForTesting(orig_bcd_usb); });
  });

  // 1. USB 2.0 (0x0200) without BOS capabilities must stall GET_DESCRIPTOR(BOS).
  this->dut().RunInDriverContext(
      [](UsbPeripheral& driver) { driver.SetBcdUsbForTesting(USB_2_0); });
  {
    fidl::Arena arena;
    std::vector<uint8_t> unused;
    auto result =
        dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));
    ASSERT_TRUE(result.ok()) << result.FormatDescription();
    ASSERT_TRUE(result->is_error());
    EXPECT_EQ(ZX_ERR_NOT_SUPPORTED, result->error_value());
  }

  // 2. USB 2.0.1 (0x0201) transition point supports BOS descriptors.
  this->dut().RunInDriverContext(
      [](UsbPeripheral& driver) { driver.SetBcdUsbForTesting(USB_2_0_1); });
  {
    fidl::Arena arena;
    std::vector<uint8_t> unused;
    auto result =
        dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));
    ASSERT_TRUE(result.ok()) << result.FormatDescription();
    ASSERT_TRUE(result->is_ok());
  }

  // 3. USB 2.1 (0x0210) supports BOS descriptors.
  this->dut().RunInDriverContext(
      [](UsbPeripheral& driver) { driver.SetBcdUsbForTesting(USB_2_1); });
  {
    fidl::Arena arena;
    std::vector<uint8_t> unused;
    auto result =
        dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));
    ASSERT_TRUE(result.ok()) << result.FormatDescription();
    ASSERT_TRUE(result->is_ok());
  }

  // 4. USB 3.1 (0x0310) SuperSpeed supports BOS descriptors.
  this->dut().RunInDriverContext(
      [](UsbPeripheral& driver) { driver.SetBcdUsbForTesting(USB_3_1); });
  {
    fidl::Arena arena;
    std::vector<uint8_t> unused;
    auto result =
        dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));
    ASSERT_TRUE(result.ok()) << result.FormatDescription();
    ASSERT_TRUE(result->is_ok());
  }

  // 5. Non-zero descriptor index or w_index must stall even on USB 2.1+ devices.
  this->dut().RunInDriverContext(
      [](UsbPeripheral& driver) { driver.SetBcdUsbForTesting(USB_2_1); });
  {
    fidl::Arena arena;
    std::vector<uint8_t> unused;

    // Non-zero descriptor index ((wValue & 0xFF) != 0).
    setup.w_value = usb_descriptor_w_value(fdescriptor::DescriptorType::kBos, 1);
    setup.w_index = 0;
    auto res_index =
        dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));
    ASSERT_TRUE(res_index.ok()) << res_index.FormatDescription();
    ASSERT_TRUE(res_index->is_error());
    EXPECT_EQ(ZX_ERR_NOT_SUPPORTED, res_index->error_value());

    // Non-zero w_index (w_index != 0).
    setup.w_value = usb_descriptor_w_value(fdescriptor::DescriptorType::kBos);
    setup.w_index = 1;
    auto res_windex =
        dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));
    ASSERT_TRUE(res_windex.ok()) << res_windex.FormatDescription();
    ASSERT_TRUE(res_windex->is_error());
    EXPECT_EQ(ZX_ERR_NOT_SUPPORTED, res_windex->error_value());
  }
}

TEST_F(ManagedUsbPeripheralTest, GetBosDescriptor) {
  // Validates standard GET_DESCRIPTOR request for the Binary Device Object Store
  // (BOS, fdescriptor::DescriptorType::kBos) descriptor per USB 3.2 Specification Section 9.6.2.
  // Validates that the returned descriptor has valid header length, descriptor type
  // fdescriptor::DescriptorType::kBos, matching total length (wTotalLength), and correct device
  // capability count.
  uint16_t orig_bcd_usb = 0;
  this->dut().RunInDriverContext(
      [&](UsbPeripheral& driver) { orig_bcd_usb = le16toh(driver.device_desc().bcd_usb); });
  auto restore_bcd_usb = fit::defer([this, orig_bcd_usb]() {
    this->dut().RunInDriverContext(
        [orig_bcd_usb](UsbPeripheral& driver) { driver.SetBcdUsbForTesting(orig_bcd_usb); });
  });

  this->dut().RunInDriverContext(
      [](UsbPeripheral& driver) { driver.SetBcdUsbForTesting(USB_3_1); });
  fdescriptor::wire::UsbSetup setup;
  setup.bm_request_type = fdescriptor::kStandardDeviceRequestIn;
  setup.b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor);
  setup.w_value = usb_descriptor_w_value(fdescriptor::DescriptorType::kBos);
  setup.w_index = 0;
  setup.w_length = sizeof(usb_bos_descriptor_t);

  fidl::Arena arena;
  auto result = dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>());

  ASSERT_TRUE(result.ok()) << result.FormatDescription();
  ASSERT_TRUE(result->is_ok());

  auto& desc = result->value()->read;
  ASSERT_EQ(desc.size(), sizeof(usb_bos_descriptor_t));
  EXPECT_EQ(desc[0], sizeof(usb_bos_descriptor_t));
  EXPECT_EQ(desc[1], fdescriptor::DescriptorType::kBos);
  usb_bos_descriptor_t bos_desc;
  std::memcpy(&bos_desc, desc.data(), sizeof(bos_desc));
  EXPECT_EQ(le16toh(bos_desc.w_total_length), sizeof(usb_bos_descriptor_t));
  EXPECT_EQ(bos_desc.b_num_device_caps, 0);
}

TEST_F(ManagedUsbPeripheralTest, GetLanguageTableStringDescriptor) {
  // Validates standard GET_DESCRIPTOR request for String Descriptor Index 0 (Language Table)
  // per USB 2.0 Specification Section 9.6.7. Returns array of supported LANGIDs (0x0409 English
  // US). Validates descriptor length, string descriptor type, and default English language ID.
  fdescriptor::wire::UsbSetup setup;
  setup.bm_request_type = fdescriptor::kStandardDeviceRequestIn;
  setup.b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor);
  setup.w_value = usb_descriptor_w_value(fdescriptor::DescriptorType::kString);
  setup.w_index = 0;
  setup.w_length = 256;

  fidl::Arena arena;
  auto result = dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>());

  ASSERT_TRUE(result.ok()) << result.FormatDescription();
  ASSERT_TRUE(result->is_ok());

  auto& desc = result->value()->read;
  ASSERT_EQ(desc.size(), 4u);
  EXPECT_EQ(desc[0], 4);
  EXPECT_EQ(desc[1], fdescriptor::DescriptorType::kString);
  // Default language is English (United States) - 0x0409 (little-endian: 0x09, 0x04).
  EXPECT_EQ(desc[2], 0x09);
  EXPECT_EQ(desc[3], 0x04);
}

TEST_F(ManagedUsbPeripheralTest, GetStatusEndpointZeroInWhenUnconfigured) {
  // Validates that GET_STATUS addressed to Endpoint 0 IN (wIndex = 0x80) is valid
  // and returns 2 bytes of zero status even before the device is configured, per
  // USB 2.0 Specification Section 9.3.4 and Table 9-3 (the default control pipe is
  // always accessible in both directions).
  fdescriptor::wire::UsbSetup setup;
  setup.bm_request_type = fdescriptor::EndpointDirection::kIn |
                          fdescriptor::RequestRecipient::kEndpoint |
                          fdescriptor::RequestType::kStandard;
  setup.b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus);
  setup.w_value = 0;
  setup.w_index = 0x80;  // EP 0 IN
  setup.w_length = 2;

  fidl::Arena arena;
  auto result = dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>());

  ASSERT_TRUE(result.ok()) << result.FormatDescription();
  ASSERT_TRUE(result->is_ok());
  auto& resp = result->value()->read;
  ASSERT_EQ(resp.size(), 2u);
  EXPECT_EQ(resp[0], 0);
  EXPECT_EQ(resp[1], 0);
}

TEST_F(UsbPeripheralReadyTest, InspectMetrics) {
  // Initial state should be PeripheralReady.
  {
    inspect::Hierarchy hierarchy;
    this->dut().RunInDriverContext([&](UsbPeripheral& driver) {
      hierarchy = usb_inspect::ReadHierarchyFromInspector(driver.inspector());
    });

    auto* dci_metrics = hierarchy.GetByPath({"usb-peripheral", "dci_metrics"});
    ASSERT_NE(dci_metrics, nullptr);
    EXPECT_THAT(*dci_metrics,
                NodeMatches(AllOf(NameMatches("dci_metrics"),
                                  PropertyList(Contains(StringIs("state", "kPeripheralReady"))))));

    auto* function_node = hierarchy.GetByPath({"usb-peripheral", "function-000"});
    ASSERT_NE(function_node, nullptr);
    EXPECT_THAT(*function_node, NodeMatches(AllOf(NameMatches("function-000"),
                                                  PropertyList(Contains(UintIs("index", 0))))));

    auto* interface_node = hierarchy.GetByPath({"usb-peripheral", "function-000", "interface-000"});
    ASSERT_NE(interface_node, nullptr);
    EXPECT_THAT(*interface_node,
                NodeMatches(AllOf(
                    NameMatches("interface-000"),
                    PropertyList(::testing::UnorderedElementsAre(
                        UintIs("interface_number", ::testing::_), UintIs("alternate_setting", 0),
                        UintIs("num_endpoints", 2), UintIs("interface_class", 255),
                        UintIs("interface_subclass", 0), UintIs("interface_protocol", 0))))));

    auto& ep_children = interface_node->children();
    ASSERT_EQ(ep_children.size(), 2u);
    EXPECT_THAT(ep_children[0],
                NodeMatches(AllOf(PropertyList(Contains(UintIs("attributes", 2))),
                                  PropertyList(Contains(UintIs("max_packet_size", 64))))));
  }

  // Connect host.
  auto connected_res = this->dci()->SetConnected(true);
  ASSERT_TRUE(connected_res.ok());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  // Check Inspect again.
  {
    inspect::Hierarchy hierarchy;
    this->dut().RunInDriverContext([&](UsbPeripheral& driver) {
      hierarchy = usb_inspect::ReadHierarchyFromInspector(driver.inspector());
    });

    auto* dci_metrics = hierarchy.GetByPath({"usb-peripheral", "dci_metrics"});
    ASSERT_NE(dci_metrics, nullptr);
    EXPECT_THAT(*dci_metrics,
                NodeMatches(AllOf(NameMatches("dci_metrics"),
                                  PropertyList(Contains(StringIs("state", "kHostConnected"))))));

    // Check dci_metrics.
    EXPECT_THAT(*dci_metrics,
                NodeMatches(AllOf(NameMatches("dci_metrics"),
                                  PropertyList(Contains(BoolIs("connected", true))))));
  }

  // Disconnect host.
  auto disconnected_res = this->dci()->SetConnected(false);
  ASSERT_TRUE(disconnected_res.ok());
  ExpectStateEventual(UsbPeripheral::DeviceState::kPeripheralReady);

  // Check Inspect again.
  {
    inspect::Hierarchy hierarchy;
    this->dut().RunInDriverContext([&](UsbPeripheral& driver) {
      hierarchy = usb_inspect::ReadHierarchyFromInspector(driver.inspector());
    });

    auto* dci_metrics = hierarchy.GetByPath({"usb-peripheral", "dci_metrics"});
    ASSERT_NE(dci_metrics, nullptr);
    EXPECT_THAT(*dci_metrics,
                NodeMatches(AllOf(NameMatches("dci_metrics"),
                                  PropertyList(Contains(StringIs("state", "kPeripheralReady"))))));

    EXPECT_THAT(*dci_metrics,
                NodeMatches(AllOf(NameMatches("dci_metrics"),
                                  PropertyList(Contains(BoolIs("connected", false))))));
  }
}

TEST_F(UsbPeripheralReadyTest, HostConnectionToggle) {
  for (int i = 0; i < 10; ++i) {
    // Connect host.
    auto connected_res = this->dci()->SetConnected(true);
    ASSERT_TRUE(connected_res.ok());
    ExpectState(UsbPeripheral::DeviceState::kHostConnected);

    // Disconnect host.
    auto disconnected_res = this->dci()->SetConnected(false);
    ASSERT_TRUE(disconnected_res.ok());
    ExpectStateEventual(UsbPeripheral::DeviceState::kPeripheralReady);
  }
}

TEST_F(UsbPeripheralReadyTest, HostDisconnectResetsConfiguration) {
  // Connect host.
  auto connected_res = this->dci()->SetConnected(true);
  ASSERT_TRUE(connected_res.ok());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  // Set configuration to 1.
  {
    fdescriptor::wire::UsbSetup setup = {
        .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
        .w_value = 1,
        .w_index = 0,
        .w_length = 0,
    };
    auto res = dci()->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_ok());
  }

  // Get configuration should be 1.
  {
    fdescriptor::wire::UsbSetup setup = {
        .bm_request_type = fdescriptor::kStandardDeviceRequestIn,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetConfiguration),
        .w_value = 0,
        .w_index = 0,
        .w_length = 1,
    };
    auto res = dci()->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_ok());
    ASSERT_EQ(res->value()->read.size(), 1u);
    EXPECT_EQ(res->value()->read[0], 1);
  }

  // Disconnect host.
  auto disconnected_res = this->dci()->SetConnected(false);
  ASSERT_TRUE(disconnected_res.ok());
  ExpectStateEventual(UsbPeripheral::DeviceState::kPeripheralReady);

  // Get configuration should be 0.
  {
    fdescriptor::wire::UsbSetup setup = {
        .bm_request_type = fdescriptor::kStandardDeviceRequestIn,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetConfiguration),
        .w_value = 0,
        .w_index = 0,
        .w_length = 1,
    };
    auto res = dci()->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_ok());
    ASSERT_EQ(res->value()->read.size(), 1u);
    EXPECT_EQ(res->value()->read[0], 0);
  }
}

TEST_F(UsbPeripheralReadyTest, DisconnectHostWhenAlreadyPeripheralReady) {
  ExpectState(UsbPeripheral::DeviceState::kPeripheralReady);
  FakeUsbFunction& fake = *function_clients_.fakes[0];
  EXPECT_FALSE(fake.set_configured_called());
  EXPECT_FALSE(fake.configured());

  {
    auto disconnected_res = this->dci()->SetConnected(false);
    ASSERT_TRUE(disconnected_res.ok());
  }

  ExpectState(UsbPeripheral::DeviceState::kPeripheralReady);

  fake.WaitUntilCalled();
  EXPECT_TRUE(fake.set_configured_called());
  EXPECT_FALSE(fake.configured());

  fake.clear_set_configured_called();
  {
    auto disconnected_res = this->dci()->SetConnected(false);
    ASSERT_TRUE(disconnected_res.ok());
  }
  ExpectState(UsbPeripheral::DeviceState::kPeripheralReady);

  // Not called again. Run in the fake's dispatcher so we know it would've
  // processed any call made as part of processing SetConnected.
  libsync::Completion comp;
  async::PostTask(fake.dispatcher()->async_dispatcher(), [&]() {
    EXPECT_FALSE(fake.set_configured_called());
    EXPECT_FALSE(fake.configured());
    comp.Signal();
  });
  ASSERT_OK(comp.Wait(zx::sec(5)));
}

TEST_F(UsbPeripheralReadyTest, GetConfigurationDescriptor) {
  // Validates standard GET_DESCRIPTOR request for the Configuration Descriptor
  // (fdescriptor::DescriptorType::kConfiguration) and its subordinate descriptors (Interface and
  // Endpoint) per USB 2.0 Specification Section 9.4.3 and Section 9.6.3. Validates configuration
  // header fields, total returned length (wTotalLength), number of interfaces, and subordinate
  // interface descriptor type and index.
  fdescriptor::wire::UsbSetup setup;
  setup.bm_request_type = fdescriptor::kStandardDeviceRequestIn;
  setup.b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor);
  setup.w_value = usb_descriptor_w_value(fdescriptor::DescriptorType::kConfiguration);
  setup.w_index = 0;
  setup.w_length = 256;

  fidl::Arena arena;
  auto result = dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>());

  ASSERT_TRUE(result.ok()) << result.FormatDescription();
  ASSERT_TRUE(result->is_ok());

  auto& desc = result->value()->read;
  ASSERT_GE(desc.size(),
            sizeof(usb_configuration_descriptor_t) + sizeof(usb_interface_info_descriptor_t));
  ASSERT_EQ(desc[0], sizeof(usb_configuration_descriptor_t));
  ASSERT_EQ(desc[1], fdescriptor::DescriptorType::kConfiguration);
  usb_configuration_descriptor_t config_desc;
  std::memcpy(&config_desc, desc.data(), sizeof(config_desc));
  EXPECT_EQ(le16toh(config_desc.w_total_length), desc.size());
  EXPECT_GE(config_desc.b_num_interfaces, 1);
  size_t config_len = config_desc.b_length;
  ASSERT_LE(config_len + sizeof(usb_interface_info_descriptor_t), desc.size());
  usb_interface_info_descriptor_t intf_desc;
  std::memcpy(&intf_desc, desc.data() + config_len, sizeof(intf_desc));
  EXPECT_EQ(intf_desc.b_length, sizeof(usb_interface_info_descriptor_t));
  EXPECT_EQ(intf_desc.b_descriptor_type, fdescriptor::DescriptorType::kInterface);
  EXPECT_EQ(intf_desc.b_interface_number, 0);
}

TEST_F(UsbPeripheralReadyTest, GetOtherSpeedConfigurationRewritesBulkToHighSpeed) {
  // UsbPeripheralReadyTest configures two Bulk endpoints stored with wMaxPacketSize = 64.
  // At Full-Speed, OTHER_SPEED_CONFIGURATION must rewrite both Bulk endpoints to 512 without
  // mutating the stored CONFIGURATION descriptor.
  ASSERT_OK(dci()->SetSpeed(fdescriptor::UsbSpeed::kFull).status());

  constexpr size_t kEp0Offset =
      sizeof(usb_configuration_descriptor_t) + sizeof(usb_interface_info_descriptor_t);
  constexpr size_t kEp1Offset = kEp0Offset + sizeof(usb_endpoint_info_descriptor_t);
  constexpr size_t kExpectedTotalLen = kEp1Offset + sizeof(usb_endpoint_info_descriptor_t);

  fidl::Arena arena;
  auto fetch_desc = [&](fdescriptor::DescriptorType desc_type, std::vector<uint8_t>* out) {
    fdescriptor::wire::UsbSetup setup{
        .bm_request_type = fdescriptor::kStandardDeviceRequestIn,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
        .w_value = usb_descriptor_w_value(desc_type),
        .w_index = 0,
        .w_length = 256,
    };
    auto res = dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_OK(res.value());
    out->assign(res->value()->read.begin(), res->value()->read.end());
  };

  std::vector<uint8_t> other_desc;
  ASSERT_NO_FATAL_FAILURE(
      fetch_desc(fdescriptor::DescriptorType::kOtherSpeedConfiguration, &other_desc));
  ASSERT_EQ(other_desc.size(), kExpectedTotalLen);
  EXPECT_EQ(other_desc[1],
            fidl::ToUnderlying(fdescriptor::DescriptorType::kOtherSpeedConfiguration));
  for (size_t offset : {kEp0Offset, kEp1Offset}) {
    usb_endpoint_info_descriptor_t ep;
    std::memcpy(&ep, other_desc.data() + offset, sizeof(ep));
    EXPECT_EQ(le16toh(ep.w_max_packet_size), 512u);
  }

  std::vector<uint8_t> active_desc;
  ASSERT_NO_FATAL_FAILURE(fetch_desc(fdescriptor::DescriptorType::kConfiguration, &active_desc));
  ASSERT_EQ(active_desc.size(), kExpectedTotalLen);
  EXPECT_EQ(active_desc[1], fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration));
  for (size_t offset : {kEp0Offset, kEp1Offset}) {
    usb_endpoint_info_descriptor_t ep;
    std::memcpy(&ep, active_desc.data() + offset, sizeof(ep));
    EXPECT_EQ(le16toh(ep.w_max_packet_size), 64u);
  }
}

TEST_F(UsbPeripheralReadyTest, GetDeviceDescriptor) {
  // Validates standard GET_DESCRIPTOR request for the Device Descriptor
  // (fdescriptor::DescriptorType::kDevice) per USB 2.0 Specification Section 9.4.3 & Section 9.6.1.
  // Validates descriptor header length, USB specification release number (bcdUSB), EP0
  // max packet size (64 bytes), and configuration count.
  fdescriptor::wire::UsbSetup setup;
  setup.bm_request_type = fdescriptor::kStandardDeviceRequestIn;
  setup.b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor);
  setup.w_value = usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice);
  setup.w_index = 0;
  setup.w_length = sizeof(usb_device_descriptor_info_t);

  fidl::Arena arena;
  auto result = dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>());

  ASSERT_TRUE(result.ok()) << result.FormatDescription();
  ASSERT_TRUE(result->is_ok());

  auto& desc = result->value()->read;
  ASSERT_EQ(desc.size(), sizeof(usb_device_descriptor_info_t));
  EXPECT_EQ(desc[0], sizeof(usb_device_descriptor_info_t));
  EXPECT_EQ(desc[1], fdescriptor::DescriptorType::kDevice);
  usb_device_descriptor_info_t dev_desc;
  std::memcpy(&dev_desc, desc.data(), sizeof(dev_desc));
  EXPECT_EQ(le16toh(dev_desc.bcd_usb), USB_2_0);
  EXPECT_EQ(dev_desc.b_max_packet_size0, 64);
  EXPECT_GE(dev_desc.b_num_configurations, 1);
}

TEST_F(UsbPeripheralReadyTest, GetDeviceQualifierDescriptor) {
  // Validates standard GET_DESCRIPTOR(DEVICE_QUALIFIER) per USB 2.0 §9.4.3 / §9.6.2 and USB 3.2
  // §9.2.6.6 / §9.4.3: speed gating, descriptor index and wIndex validation, bcdUSB >= 0x0200
  // requirement, and descriptor header fields.
  fidl::Arena arena;
  auto make_get_qual = [](uint8_t desc_idx = 0, uint16_t w_index = 0,
                          uint16_t w_length = sizeof(usb_device_qualifier_descriptor_t)) {
    return fdescriptor::wire::UsbSetup{
        .bm_request_type = fdescriptor::kStandardDeviceRequestIn,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
        .w_value = usb_descriptor_w_value(fdescriptor::DescriptorType::kDeviceQualifier, desc_idx),
        .w_index = w_index,
        .w_length = w_length,
    };
  };
  auto expect_not_supported = [&](fdescriptor::wire::UsbSetup setup) {
    auto res = dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_error());
    EXPECT_STATUS(res->error_value(), ZX_ERR_NOT_SUPPORTED);
  };

  for (auto invalid_speed : {
           fdescriptor::UsbSpeed::kSuper,
           fdescriptor::UsbSpeed::kEnhancedSuper,
           fdescriptor::UsbSpeed::kLow,
           fdescriptor::UsbSpeed::kUndefined,
       }) {
    ASSERT_OK(dci()->SetSpeed(invalid_speed).status());
    expect_not_supported(make_get_qual());
  }

  for (auto valid_speed : {
           fdescriptor::UsbSpeed::kHigh,
           fdescriptor::UsbSpeed::kFull,
       }) {
    ASSERT_OK(dci()->SetSpeed(valid_speed).status());

    auto result = dci().buffer(arena)->Control(make_get_qual(), fidl::VectorView<uint8_t>());
    ASSERT_TRUE(result.ok()) << result.FormatDescription();
    ASSERT_TRUE(result->is_ok());

    auto& desc = result->value()->read;
    ASSERT_EQ(desc.size(), sizeof(usb_device_qualifier_descriptor_t));
    EXPECT_EQ(desc[0], sizeof(usb_device_qualifier_descriptor_t));
    EXPECT_EQ(desc[1], fdescriptor::DescriptorType::kDeviceQualifier);
    usb_device_qualifier_descriptor_t qualifier;
    std::memcpy(&qualifier, desc.data(), sizeof(qualifier));
    EXPECT_EQ(le16toh(qualifier.bcd_usb), USB_2_0);
    EXPECT_EQ(qualifier.b_reserved, 0);
    EXPECT_GE(qualifier.b_num_configurations, 1);

    expect_not_supported(make_get_qual(/*desc_idx=*/1));
    expect_not_supported(make_get_qual(/*desc_idx=*/0, /*w_index=*/1));
  }

  // USB 1.x devices (bcdUSB < 0x0200) must reject DEVICE_QUALIFIER per USB 2.0 §9.6.2.
  ASSERT_OK(dci()->SetSpeed(fdescriptor::UsbSpeed::kFull).status());
  dut().RunInDriverContext([](UsbPeripheral& driver) { driver.SetBcdUsbForTesting(0x0110); });
  expect_not_supported(make_get_qual());
}

TEST_F(ManagedUsbPeripheralTest, DeviceQualifierFieldsClampingAndTruncation) {
  auto client = this->Client();
  fidl::Arena arena;
  auto make_qual_req = [](uint16_t w_length) {
    return fdescriptor::wire::UsbSetup{
        .bm_request_type = fdescriptor::kStandardDeviceRequestIn,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
        .w_value = usb_descriptor_w_value(fdescriptor::DescriptorType::kDeviceQualifier, 0),
        .w_index = 0,
        .w_length = w_length,
    };
  };

  // Before SetConfiguration, device_desc_.b_length is 0. High-Speed DEVICE_QUALIFIER must return
  // ZX_ERR_INTERNAL instead of failing the bcdUSB < USB_2_0 check with ZX_ERR_NOT_SUPPORTED.
  ASSERT_OK(dci()->SetSpeed(fdescriptor::UsbSpeed::kHigh).status());
  {
    auto unset_res = dci().buffer(arena)->Control(
        make_qual_req(sizeof(usb_device_qualifier_descriptor_t)), fidl::VectorView<uint8_t>());
    ASSERT_TRUE(unset_res.ok()) << unset_res.FormatDescription();
    ASSERT_TRUE(unset_res->is_error());
    EXPECT_STATUS(unset_res->error_value(), ZX_ERR_INTERNAL);
  }

  fperipheral::wire::DeviceDescriptor dev_desc =
      UsbPeripheralReadyTest::CreateTestDeviceDescriptor();
  dev_desc.bcd_usb = htole16(USB_3_0);
  dev_desc.b_device_class = 0xef;
  dev_desc.b_device_sub_class = 0x02;
  dev_desc.b_device_protocol = 0x01;
  dev_desc.b_max_packet_size0 = 9;

  auto configs = UsbPeripheralReadyTest::CreateTestFunctionDescriptors(arena);
  auto set_desc_res = client->SetConfiguration(dev_desc, configs);
  ASSERT_TRUE(set_desc_res.ok()) << set_desc_res.FormatDescription();
  ASSERT_TRUE(set_desc_res->is_ok());

  auto read_qualifier = [&](usb_device_qualifier_descriptor_t* out) {
    auto res = dci().buffer(arena)->Control(
        make_qual_req(sizeof(usb_device_qualifier_descriptor_t)), fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_OK(res.value());
    ASSERT_EQ(res->value()->read.size(), sizeof(usb_device_qualifier_descriptor_t));
    std::memcpy(out, res->value()->read.data(), sizeof(*out));
  };

  // Full 10-byte read: clamps bcdUSB >= 0x0300 to 0x0210 and maps USB 3.x bMaxPacketSize0 (9 ->
  // 64).
  usb_device_qualifier_descriptor_t qualifier{};
  ASSERT_NO_FATAL_FAILURE(read_qualifier(&qualifier));
  EXPECT_EQ(qualifier.b_length, sizeof(usb_device_qualifier_descriptor_t));
  EXPECT_EQ(qualifier.b_descriptor_type,
            fidl::ToUnderlying(fdescriptor::DescriptorType::kDeviceQualifier));
  EXPECT_EQ(le16toh(qualifier.bcd_usb), USB_2_1);
  EXPECT_EQ(qualifier.b_device_class, 0xefu);
  EXPECT_EQ(qualifier.b_device_sub_class, 0x02u);
  EXPECT_EQ(qualifier.b_device_protocol, 0x01u);
  EXPECT_EQ(qualifier.b_max_packet_size0, 64u);
  EXPECT_EQ(qualifier.b_num_configurations, 1u);
  EXPECT_EQ(qualifier.b_reserved, 0u);

  // Verify bcdUSB preservation/clamping (USB 3.2 §9.2.6.6 / §9.6.1) and bMaxPacketSize0 mapping
  // using ClearFunctions + SetConfiguration to vary the device descriptor.
  struct ClampingCase {
    fdescriptor::UsbSpeed speed;
    uint16_t bcd_usb;
    uint8_t input_mps0;
    uint16_t expected_bcd_usb;
    uint8_t expected_mps0;
  };
  constexpr ClampingCase kClampingCases[] = {
      // bcdUSB preservation and >= USB_3_0 clamping.
      {
          .speed = fdescriptor::UsbSpeed::kHigh,
          .bcd_usb = USB_2_0,
          .input_mps0 = 64,
          .expected_bcd_usb = USB_2_0,
          .expected_mps0 = 64,
      },
      {
          .speed = fdescriptor::UsbSpeed::kHigh,
          .bcd_usb = USB_2_0_1,
          .input_mps0 = 64,
          .expected_bcd_usb = USB_2_0_1,
          .expected_mps0 = 64,
      },
      {
          .speed = fdescriptor::UsbSpeed::kHigh,
          .bcd_usb = USB_2_1,
          .input_mps0 = 64,
          .expected_bcd_usb = USB_2_1,
          .expected_mps0 = 64,
      },
      {
          .speed = fdescriptor::UsbSpeed::kHigh,
          .bcd_usb = USB_3_0,
          .input_mps0 = 64,
          .expected_bcd_usb = USB_2_1,
          .expected_mps0 = 64,
      },
      {
          .speed = fdescriptor::UsbSpeed::kHigh,
          .bcd_usb = USB_3_1,
          .input_mps0 = 9,
          .expected_bcd_usb = USB_2_1,
          .expected_mps0 = 64,
      },
      // Valid Full-Speed bMaxPacketSize0 values preserved at High-Speed.
      {
          .speed = fdescriptor::UsbSpeed::kHigh,
          .bcd_usb = USB_2_0,
          .input_mps0 = 8,
          .expected_bcd_usb = USB_2_0,
          .expected_mps0 = 8,
      },
      {
          .speed = fdescriptor::UsbSpeed::kHigh,
          .bcd_usb = USB_2_0,
          .input_mps0 = 16,
          .expected_bcd_usb = USB_2_0,
          .expected_mps0 = 16,
      },
      {
          .speed = fdescriptor::UsbSpeed::kHigh,
          .bcd_usb = USB_2_0,
          .input_mps0 = 32,
          .expected_bcd_usb = USB_2_0,
          .expected_mps0 = 32,
      },
      // Invalid High-Speed values (9 below USB_3_0, 0, 128) warn and clamp to 64.
      {
          .speed = fdescriptor::UsbSpeed::kHigh,
          .bcd_usb = USB_2_1,
          .input_mps0 = 9,
          .expected_bcd_usb = USB_2_1,
          .expected_mps0 = 64,
      },
      {
          .speed = fdescriptor::UsbSpeed::kHigh,
          .bcd_usb = USB_2_0,
          .input_mps0 = 0,
          .expected_bcd_usb = USB_2_0,
          .expected_mps0 = 64,
      },
      {
          .speed = fdescriptor::UsbSpeed::kHigh,
          .bcd_usb = USB_2_0,
          .input_mps0 = 128,
          .expected_bcd_usb = USB_2_0,
          .expected_mps0 = 64,
      },
      // Full-Speed always reports 64 for the alternate High-Speed descriptor.
      {
          .speed = fdescriptor::UsbSpeed::kFull,
          .bcd_usb = USB_2_0,
          .input_mps0 = 8,
          .expected_bcd_usb = USB_2_0,
          .expected_mps0 = 64,
      },
      {
          .speed = fdescriptor::UsbSpeed::kFull,
          .bcd_usb = USB_3_0,
          .input_mps0 = 9,
          .expected_bcd_usb = USB_2_1,
          .expected_mps0 = 64,
      },
  };
  for (const auto& tc : kClampingCases) {
    SCOPED_TRACE(testing::Message()
                 << "speed=" << static_cast<unsigned>(fidl::ToUnderlying(tc.speed)) << " bcd_usb=0x"
                 << std::hex << tc.bcd_usb << std::dec
                 << " input_mps0=" << static_cast<unsigned>(tc.input_mps0));
    auto clear_res = client->ClearFunctions();
    ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();
    dev_desc.bcd_usb = htole16(tc.bcd_usb);
    dev_desc.b_max_packet_size0 = tc.input_mps0;
    auto set_res = client->SetConfiguration(dev_desc, configs);
    ASSERT_TRUE(set_res.ok()) << set_res.FormatDescription();
    ASSERT_TRUE(set_res->is_ok());

    ASSERT_OK(dci()->SetSpeed(tc.speed).status());
    ASSERT_NO_FATAL_FAILURE(read_qualifier(&qualifier));
    EXPECT_EQ(le16toh(qualifier.bcd_usb), tc.expected_bcd_usb);
    EXPECT_EQ(qualifier.b_max_packet_size0, tc.expected_mps0);
  }

  // wLength > 10 clamps to 10 bytes, wLength == 0 returns 0 bytes without UB, and short wLength
  // (4, 8) truncates cleanly.
  auto over_res = dci().buffer(arena)->Control(make_qual_req(64), fidl::VectorView<uint8_t>());
  ASSERT_TRUE(over_res.ok());
  ASSERT_OK(over_res.value());
  EXPECT_EQ(over_res->value()->read.size(), sizeof(usb_device_qualifier_descriptor_t));

  auto zero_res = dci().buffer(arena)->Control(make_qual_req(0), fidl::VectorView<uint8_t>());
  ASSERT_TRUE(zero_res.ok());
  ASSERT_OK(zero_res.value());
  EXPECT_EQ(zero_res->value()->read.size(), 0u);

  for (uint16_t short_len : {uint16_t{4}, uint16_t{8}}) {
    SCOPED_TRACE(testing::Message() << "short_len=" << short_len);
    auto short_res =
        dci().buffer(arena)->Control(make_qual_req(short_len), fidl::VectorView<uint8_t>());
    ASSERT_TRUE(short_res.ok());
    ASSERT_OK(short_res.value());
    ASSERT_EQ(short_res->value()->read.size(), short_len);
    EXPECT_EQ(short_res->value()->read[0], sizeof(usb_device_qualifier_descriptor_t));
    EXPECT_EQ(short_res->value()->read[1],
              fidl::ToUnderlying(fdescriptor::DescriptorType::kDeviceQualifier));
  }
}

TEST_F(UnmanagedUsbPeripheralTest, ClearFunctionsWhenNoneAdded) {
  ASSERT_NO_FATAL_FAILURE(StartDriverWithConfig(usb_peripheral_config::Config{}));

  auto client = this->Client();

  zx::result endpoints = fidl::CreateEndpoints<fperipheral::Events>();
  ASSERT_OK(endpoints);

  FakeEvents fake_events;
  fake_events.Bind(std::move(endpoints->server));

  auto set_listener_res = client->SetStateChangeListener(std::move(endpoints->client));
  ASSERT_TRUE(set_listener_res.ok()) << set_listener_res.FormatDescription();

  // Clear functions - should work immediately.
  auto clear_res = client->ClearFunctions();
  ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();

  fake_events.WaitUntilCleared(this->dut().runtime());
  fake_events.Unbind();

  // Verify Inspect state is kNoConfiguration.
  ExpectState(UsbPeripheral::DeviceState::kNoConfiguration);
}

TEST_F(UnmanagedUsbPeripheralTest, GetConfiguration) {
  ASSERT_NO_FATAL_FAILURE(StartDriverWithConfig(usb_peripheral_config::Config{}));

  auto client = this->Client();

  // Before any configuration is set, GetConfiguration returns the default device descriptor with
  // an empty configuration list.
  {
    auto res = client->GetConfiguration();
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_ok());
    EXPECT_TRUE(res->value()->config_descriptors.empty());
    const auto& dev_desc = res->value()->device_desc;
    EXPECT_EQ(dev_desc.bcd_usb, USB_2_0);
    EXPECT_EQ(dev_desc.b_max_packet_size0, 64);
    EXPECT_EQ(dev_desc.bcd_device, 0x0100);
    EXPECT_EQ(dev_desc.b_num_configurations, 0);
  }

  // Set device descriptor and configuration.
  {
    fperipheral::wire::DeviceDescriptor dev_desc = {
        .bcd_usb = 0x0200,
        .b_device_class = 0,
        .b_device_sub_class = 0,
        .b_device_protocol = 0,
        .b_max_packet_size0 = 64,
        .id_vendor = 0x18d1,
        .id_product = 0xa001,
        .bcd_device = 0x0100,
        .manufacturer = fidl::StringView::FromExternal("Google"),
        .product = fidl::StringView::FromExternal("Fuchsia"),
        .serial = fidl::StringView::FromExternal("12345678"),
        .b_num_configurations = 1,
    };

    fidl::Arena arena;
    fidl::VectorView<fperipheral::wire::FunctionDescriptor> functions(arena, 1);
    functions[0] = fperipheral::wire::FunctionDescriptor{
        .interface_class = 0xff,
        .interface_subclass = 0x00,
        .interface_protocol = 0x00,
    };
    fidl::VectorView<fidl::VectorView<fperipheral::wire::FunctionDescriptor>> configs(arena, 1);
    configs[0] = functions;

    auto set_desc_res = client->SetConfiguration(dev_desc, configs);
    ASSERT_TRUE(set_desc_res.ok()) << set_desc_res.FormatDescription();
    ASSERT_TRUE(set_desc_res->is_ok());
  }

  // Verify GetConfiguration returns the configured descriptors and strings.
  {
    auto res = client->GetConfiguration();
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_ok());
    const auto& dev_desc = res->value()->device_desc;
    EXPECT_EQ(dev_desc.id_vendor, 0x18d1);
    EXPECT_EQ(dev_desc.id_product, 0xa001);
    EXPECT_EQ(std::string_view(dev_desc.manufacturer.data(), dev_desc.manufacturer.size()),
              "Google");
    EXPECT_EQ(std::string_view(dev_desc.product.data(), dev_desc.product.size()), "Fuchsia");
    EXPECT_EQ(std::string_view(dev_desc.serial.data(), dev_desc.serial.size()), "12345678");
  }
}

TEST_F(UnmanagedUsbPeripheralTest, SetConfigurationRejectsEmptyConfigurations) {
  StartDriverWithConfig(usb_peripheral_config::Config{});

  auto client = this->Client();
  fperipheral::wire::DeviceDescriptor dev_desc = {
      .bcd_usb = 0x0200,
      .b_max_packet_size0 = 64,
      .id_vendor = 0x18d1,
      .id_product = 0xa001,
      .bcd_device = 0x0100,
      .manufacturer = fidl::StringView::FromExternal("Google"),
      .product = fidl::StringView::FromExternal("Fuchsia"),
      .serial = fidl::StringView::FromExternal("12345678"),
      .b_num_configurations = 1,
  };

  // Empty outer config_descriptors vector returns ZX_ERR_INVALID_ARGS without crashing.
  {
    fidl::Arena arena;
    fidl::VectorView<fidl::VectorView<fperipheral::wire::FunctionDescriptor>> empty_configs(arena,
                                                                                            0);
    auto res = client->SetConfiguration(dev_desc, empty_configs);
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), ZX_ERR_INVALID_ARGS);
  }

  // Empty inner function descriptor list returns ZX_ERR_INVALID_ARGS and leaves no partial
  // configuration behind.
  {
    fidl::Arena arena;
    fidl::VectorView<fperipheral::wire::FunctionDescriptor> empty_funcs(arena, 0);
    fidl::VectorView<fidl::VectorView<fperipheral::wire::FunctionDescriptor>> configs(arena, 1);
    configs[0] = empty_funcs;
    auto res = client->SetConfiguration(dev_desc, configs);
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), ZX_ERR_INVALID_ARGS);

    auto get_res = client->GetConfiguration();
    ASSERT_TRUE(get_res.ok()) << get_res.FormatDescription();
    ASSERT_TRUE(get_res->is_ok());
    EXPECT_TRUE(get_res->value()->config_descriptors.empty());
    const auto& desc = get_res->value()->device_desc;
    EXPECT_EQ(desc.b_num_configurations, 0);
    // The rejected request did not touch the boot-time device strings.
    EXPECT_EQ(std::string_view(desc.manufacturer.data(), desc.manufacturer.size()), kManufacturer);
    EXPECT_EQ(std::string_view(desc.serial.data(), desc.serial.size()), kSerialNumber);
  }
}

TEST_F(UnmanagedUsbPeripheralTest, GetConfigurationKeepsDeviceDescriptorAfterClearFunctions) {
  StartDriverWithConfig(usb_peripheral_config::Config{});

  auto client = this->Client();

  zx::result endpoints = fidl::CreateEndpoints<fperipheral::Events>();
  ASSERT_OK(endpoints);
  FakeEvents fake_events;
  fake_events.Bind(std::move(endpoints->server));
  auto set_listener_res = client->SetStateChangeListener(std::move(endpoints->client));
  ASSERT_TRUE(set_listener_res.ok()) << set_listener_res.FormatDescription();

  fperipheral::wire::DeviceDescriptor dev_desc = {
      .bcd_usb = 0x0200,
      .b_max_packet_size0 = 64,
      .id_vendor = 0x18d1,
      .id_product = 0xa001,
      .bcd_device = 0x0100,
      .manufacturer = fidl::StringView::FromExternal("Google"),
      .product = fidl::StringView::FromExternal("Fuchsia"),
      .serial = fidl::StringView::FromExternal("12345678"),
      .b_num_configurations = 1,
  };
  fidl::Arena arena;
  fidl::VectorView<fperipheral::wire::FunctionDescriptor> functions(arena, 1);
  functions[0] = fperipheral::wire::FunctionDescriptor{
      .interface_class = 0xff,
      .interface_subclass = 0x00,
      .interface_protocol = 0x00,
  };
  fidl::VectorView<fidl::VectorView<fperipheral::wire::FunctionDescriptor>> configs(arena, 1);
  configs[0] = functions;

  auto set_res = client->SetConfiguration(dev_desc, configs);
  ASSERT_TRUE(set_res.ok()) << set_res.FormatDescription();
  ASSERT_TRUE(set_res->is_ok());

  auto clear_res = client->ClearFunctions();
  ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();
  fake_events.WaitUntilCleared(this->dut().runtime());

  // ClearFunctions() keeps the device identity (VID, manufacturer, serial) and resets the
  // function-derived PID, product string and configuration count.
  {
    auto res = client->GetConfiguration();
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_ok());
    EXPECT_TRUE(res->value()->config_descriptors.empty());
    const auto& desc = res->value()->device_desc;
    EXPECT_EQ(desc.b_num_configurations, 0);
    EXPECT_EQ(desc.id_vendor, 0x18d1);
    EXPECT_EQ(desc.id_product, 0);
    EXPECT_EQ(std::string_view(desc.manufacturer.data(), desc.manufacturer.size()), "Google");
    EXPECT_TRUE(desc.product.empty());
    EXPECT_EQ(std::string_view(desc.serial.data(), desc.serial.size()), "12345678");
  }
  this->dut().RunInDriverContext(
      [](UsbPeripheral& driver) { EXPECT_EQ(driver.allocated_strings_count_for_testing(), 2u); });

  // Applying a new configuration replaces the retained device strings instead of adding to them.
  dev_desc.manufacturer = fidl::StringView::FromExternal("Other");
  auto reset_res = client->SetConfiguration(dev_desc, configs);
  ASSERT_TRUE(reset_res.ok()) << reset_res.FormatDescription();
  ASSERT_TRUE(reset_res->is_ok());
  {
    auto res = client->GetConfiguration();
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_ok());
    EXPECT_EQ(res->value()->config_descriptors.size(), 1u);
    const auto& desc = res->value()->device_desc;
    EXPECT_EQ(desc.b_num_configurations, 1);
    EXPECT_EQ(desc.id_product, 0xa001);
    EXPECT_EQ(std::string_view(desc.manufacturer.data(), desc.manufacturer.size()), "Other");
    EXPECT_EQ(std::string_view(desc.product.data(), desc.product.size()), "Fuchsia");
    EXPECT_EQ(std::string_view(desc.serial.data(), desc.serial.size()), "12345678");
  }
  // Only the three device strings remain allocated; nothing accumulated across reconfiguration.
  this->dut().RunInDriverContext(
      [](UsbPeripheral& driver) { EXPECT_EQ(driver.allocated_strings_count_for_testing(), 3u); });

  fake_events.Unbind();
}

TEST_F(UnmanagedUsbPeripheralTest, ClearFunctionsDoubleCallIsNoOp) {
  ASSERT_NO_FATAL_FAILURE(StartDriverWithConfig(usb_peripheral_config::Config{}));

  auto client = this->Client();

  zx::result endpoints = fidl::CreateEndpoints<fperipheral::Events>();
  ASSERT_OK(endpoints);

  FakeEvents fake_events;
  fake_events.Bind(std::move(endpoints->server));

  auto set_listener_res = client->SetStateChangeListener(std::move(endpoints->client));
  ASSERT_TRUE(set_listener_res.ok()) << set_listener_res.FormatDescription();

  // Clear functions once.
  auto clear_res = client->ClearFunctions();
  ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();
  fake_events.WaitUntilCleared(this->dut().runtime());

  // Clear functions twice - should succeed and be a no-op since no functions are bound.
  auto clear_res2 = client->ClearFunctions();
  ASSERT_TRUE(clear_res2.ok()) << clear_res2.FormatDescription();

  fake_events.Unbind();
  ExpectState(UsbPeripheral::DeviceState::kNoConfiguration);
}

TEST_F(UnmanagedUsbPeripheralTest, KbootFunctionsOverrideFunctions) {
  usb_peripheral_config::Config config;
  config.functions() = {"ums"};
  config.kboot_functions() = "cdc,adb";
  StartDriverWithConfig(config);

  fdescriptor::wire::UsbSetup setup;
  setup.bm_request_type = fdescriptor::kStandardDeviceRequestIn;
  setup.b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor);
  setup.w_value = usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice);
  setup.w_index = 0;
  setup.w_length = sizeof(usb_device_descriptor_info_t);

  fidl::Arena arena;
  std::vector<uint8_t> unused;
  fidl::WireUnownedResult result =
      dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>::FromExternal(unused));

  ASSERT_TRUE(result.ok());
  ASSERT_FALSE(result->is_error());
  ASSERT_EQ(sizeof(usb_device_descriptor_info_t), result->value()->read.size());

  usb_device_descriptor_info_t desc;
  std::memcpy(&desc, result->value()->read.data(), sizeof(usb_device_descriptor_info_t));

  // Determined by config.kboot_functions() above.
  ASSERT_EQ(GOOGLE_USB_CDC_AND_ADB_PID, desc.id_product);
}

TEST_F(UnmanagedUsbPeripheralTest, ClearFunctionsWhenAlreadyUnbound) {
  usb_peripheral_config::Config config;
  config.functions() = {"test", "cdc"};
  StartDriverWithConfig(config);

  auto client = Client();

  zx::result endpoints = fidl::CreateEndpoints<fperipheral::Events>();
  ASSERT_OK(endpoints);

  FakeEvents fake_events;
  fake_events.Bind(std::move(endpoints->server));

  auto set_listener_res = client->SetStateChangeListener(std::move(endpoints->client));
  ASSERT_TRUE(set_listener_res.ok()) << set_listener_res.FormatDescription();

  // Trigger framework-level removal for BOTH function-000 and function-001.
  SimulateFunctionUnbind({"function-000", "function-001"});

  // Process unbind handlers.
  this->dut().runtime().RunUntilIdle();

  // The peripheral driver should detect the spontaneous unbind and drop to kWaitForFunctionBind.
  ExpectState(UsbPeripheral::DeviceState::kWaitForFunctionBind);
  ExpectControllerStarted(false);

  // Verify that the framework has actually removed the nodes.
  WaitUntilChildNodeCount(0);

  // Call ClearFunctions. Since they are already unbound, this will return immediately.
  auto clear_res = client->ClearFunctions();
  ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();
  ExpectState(UsbPeripheral::DeviceState::kNoConfiguration);
  ExpectControllerStarted(false);

  // Verify that the node count remains zero.
  ExpectChildNodeCount(0);

  fake_events.WaitUntilCleared(this->dut().runtime());
  fake_events.Unbind();

  ExpectState(UsbPeripheral::DeviceState::kNoConfiguration);
}

TEST_F(UnmanagedUsbPeripheralTest, ClearFunctionsDuringBind) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto client = Client();

  // We are now in kWaitForFunctionBind (as child devices were added).
  ExpectState(UsbPeripheral::DeviceState::kWaitForFunctionBind);

  // Call ClearFunctions before any function driver has registered.
  auto clear_res = client->ClearFunctions();
  ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();

  // Process the unbinds.
  this->dut().runtime().RunUntilIdle();

  // Should reach kNoConfiguration.
  ExpectState(UsbPeripheral::DeviceState::kNoConfiguration);
}

TEST_F(UnmanagedUsbPeripheralReadyTest, FunctionInterfaceClosedButNodeBound) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients = TransitionToPeripheralReady();
  ASSERT_OK(function_clients);

  // Simulate a function driver closing its interface.
  {
    function_clients.value().clients[0] = {};
  }

  // The peripheral driver should detect this and drop back to kWaitForFunctionBind.
  WaitUntilState(UsbPeripheral::DeviceState::kWaitForFunctionBind);
}

TEST_F(UnmanagedUsbPeripheralReadyTest, FunctionInterfaceClosedInHostConnectedState) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients = TransitionToPeripheralReady();
  ASSERT_OK(function_clients);

  // Connect host using the DCI interface.
  auto connected_res = this->dci()->SetConnected(true);
  ASSERT_TRUE(connected_res.ok()) << connected_res.FormatDescription();
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  // Simulate a function driver closing its interface.
  {
    function_clients.value().clients[0] = {};
  }

  // The peripheral driver should detect this, take the peripheral offline,
  // and drop back to kWaitForFunctionBind (even if host was connected).
  WaitUntilState(UsbPeripheral::DeviceState::kWaitForFunctionBind);

  // Check that the controller was stopped.
  ExpectControllerStarted(false);
}

TEST_F(UnmanagedUsbPeripheralReadyTest, FunctionUnbindDuringTeardown) {
  usb_peripheral_config::Config config;
  config.functions() = {"test", "cdc"};
  StartDriverWithConfig(config);

  auto client = Client();

  auto function_clients = TransitionToPeripheralReady(2);
  ASSERT_OK(function_clients);

  ExpectState(UsbPeripheral::DeviceState::kPeripheralReady);

  // Trigger an unsolicited unbind for one function.
  SimulateFunctionUnbind({"function-000"});

  // Start ClearFunctions.
  auto clear_res = client->ClearFunctions();
  ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();

  WaitUntilState(UsbPeripheral::DeviceState::kNoConfiguration);
}

TEST_F(UnmanagedUsbPeripheralReadyTest, FaultyFunctionInterfaceReset) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients = TransitionToPeripheralReady();
  ASSERT_OK(function_clients);

  // Faulty function driver closes its interface but doesn't unbind the node.
  {
    function_clients.value().clients[0] = {};
  }

  // The peripheral driver should detect this and drop back to kWaitForFunctionBind.
  WaitUntilState(UsbPeripheral::DeviceState::kWaitForFunctionBind);

  // Restore again by re-configuring.
  {
    auto peripheral_client = ConnectPeripheral();
    ASSERT_OK(peripheral_client);

    auto clear_res = peripheral_client.value()->ClearFunctions();
    ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();

    fperipheral::wire::DeviceDescriptor device_desc = CreateTestDeviceDescriptor();

    fidl::Arena arena;
    auto configs = CreateTestFunctionDescriptors(arena);

    auto set_config_res = peripheral_client.value()->SetConfiguration(device_desc, configs);
    ASSERT_TRUE(set_config_res.ok()) << set_config_res.FormatDescription();
    ASSERT_TRUE(set_config_res->is_ok()) << zx_status_get_string(set_config_res->error_value());

    auto function_clients = TransitionToPeripheralReady();
    ASSERT_OK(function_clients);
  }
}

TEST_F(UnmanagedUsbPeripheralTest, PartialFunctionRegistration) {
  usb_peripheral_config::Config config;
  config.functions() = {"test", "cdc"};
  StartDriverWithConfig(config);

  // We should be in kWaitForFunctionBind because only 0/2 functions are registered.
  ExpectState(UsbPeripheral::DeviceState::kWaitForFunctionBind);

  // Bind one function.
  zx::result function_client = ConnectFunction();
  ASSERT_OK(function_client);

  // Still kWaitForFunctionBind (1/2 registered).
  ExpectState(UsbPeripheral::DeviceState::kWaitForFunctionBind);

  // Unbind that one function by closing the client.
  {
    function_client.value() = {};
  }

  // We can't wait for FunctionsCleared here because one function is still registered (virtually).
  // But we can wait for the state to be stable.
  this->dut().runtime().RunUntilIdle();
  ExpectState(UsbPeripheral::DeviceState::kWaitForFunctionBind);
}

TEST_F(UnmanagedUsbPeripheralTest, PrepareStopTransitionFromNoConfiguration) {
  // Driver started without config reaches kNoConfiguration.
  StartDriverWithConfig({});
  // TearDown will call StopDriver which will in turn call PrepareStop and verify controller is
  // stopped.
}

TEST_F(UnmanagedUsbPeripheralTest, PrepareStopTransitionFromWaitForFunctionBind) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);
  this->dut().runtime().RunUntilIdle();
  ExpectState(UsbPeripheral::DeviceState::kWaitForFunctionBind);

  // TearDown will call StopDriver which will in turn call PrepareStop and verify controller is
  // stopped.
}

TEST_F(UnmanagedUsbPeripheralTest, ClearFunctionsFromNoConfiguration) {
  ASSERT_NO_FATAL_FAILURE(StartDriverWithConfig(usb_peripheral_config::Config{}));
  auto client = Client();
  auto clear_res = client->ClearFunctions();
  ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();

  this->dut().runtime().RunUntilIdle();
  ExpectState(UsbPeripheral::DeviceState::kNoConfiguration);
}

TEST_F(UnmanagedUsbPeripheralTest, ClearFunctionsFromWaitForFunctionBind) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);
  this->dut().runtime().RunUntilIdle();
  ExpectState(UsbPeripheral::DeviceState::kWaitForFunctionBind);

  auto client = Client();
  auto clear_res = client->ClearFunctions();
  ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();

  this->dut().runtime().RunUntilIdle();
  ExpectState(UsbPeripheral::DeviceState::kNoConfiguration);

  ExpectControllerStarted(false);
}

TEST_F(UnmanagedUsbPeripheralReadyTest, ClearFunctionsFromPeripheralReady) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);
  auto function_clients = TransitionToPeripheralReady();
  ASSERT_OK(function_clients);
  ExpectState(UsbPeripheral::DeviceState::kPeripheralReady);

  auto client = Client();
  auto clear_res = client->ClearFunctions();
  ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();

  this->dut().runtime().RunUntilIdle();
  ExpectState(UsbPeripheral::DeviceState::kNoConfiguration);

  ExpectControllerStarted(false);
}

TEST_F(UnmanagedUsbPeripheralReadyTest, ClearFunctionsFromHostConnected) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);
  auto function_clients = TransitionToPeripheralReady();
  ASSERT_OK(function_clients);
  ExpectState(UsbPeripheral::DeviceState::kPeripheralReady);

  auto connected_res = this->dci()->SetConnected(true);
  ASSERT_TRUE(connected_res.ok()) << connected_res.FormatDescription();
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  auto client = Client();
  auto clear_res = client->ClearFunctions();
  ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();

  this->dut().runtime().RunUntilIdle();
  ExpectState(UsbPeripheral::DeviceState::kNoConfiguration);

  ExpectControllerStarted(false);
}

TEST_F(UnmanagedUsbPeripheralReadyTest, PrepareStopTransitionFromPeripheralReady) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);
  this->dut().runtime().RunUntilIdle();
  auto function_clients = TransitionToPeripheralReady();
  ASSERT_OK(function_clients);
  ExpectState(UsbPeripheral::DeviceState::kPeripheralReady);

  // TearDown will call StopDriver which will in turn call PrepareStop and verify controller is
  // stopped.
}

TEST_F(UnmanagedUsbPeripheralReadyTest, PrepareStopTransitionFromHostConnected) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);
  this->dut().runtime().RunUntilIdle();
  auto function_clients = TransitionToPeripheralReady();
  ASSERT_OK(function_clients);
  ExpectState(UsbPeripheral::DeviceState::kPeripheralReady);

  auto connected_res = this->dci()->SetConnected(true);
  ASSERT_TRUE(connected_res.ok()) << connected_res.FormatDescription();
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  // TearDown will call StopDriver which will in turn call PrepareStop and verify controller is
  // stopped.
}

TEST_F(UnmanagedUsbPeripheralTest, PartialFunctionNodeUnbind) {
  usb_peripheral_config::Config config;
  config.functions() = {"test", "cdc"};
  StartDriverWithConfig(config);

  // We should be in kWaitForFunctionBind because only 0/2 functions are registered.
  ExpectState(UsbPeripheral::DeviceState::kWaitForFunctionBind);

  // Bind one function (by connecting its interface). State remains kWaitForFunctionBind.
  {
    zx::result function_client = ConnectFunction();
    ASSERT_OK(function_client);
  }
  ExpectState(UsbPeripheral::DeviceState::kWaitForFunctionBind);

  // Simulate one function provider (the child node) unbinding entirely.
  // This is different from just closing the UsbFunction interface.
  SimulateFunctionUnbind({"function-001"});

  // State should stay kWaitForFunctionBind.
  this->dut().runtime().RunUntilIdle();
  ExpectState(UsbPeripheral::DeviceState::kWaitForFunctionBind);
}

TEST_F(UnmanagedUsbPeripheralReadyTest, ClearFunctionsAfterPartialFunctionUnbind) {
  usb_peripheral_config::Config config;
  config.functions() = {"test", "cdc"};
  StartDriverWithConfig(config);

  auto function_clients = TransitionToPeripheralReady(2);
  ASSERT_OK(function_clients);

  auto client = Client();

  // Simulate one function provider (the child node) unbinding.
  SimulateFunctionUnbind({"function-000"});

  // State should drop to kWaitForFunctionBind.
  WaitUntilState(UsbPeripheral::DeviceState::kWaitForFunctionBind);

  // Call ClearFunctions.
  auto clear_res = client->ClearFunctions();
  ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();

  WaitUntilState(UsbPeripheral::DeviceState::kNoConfiguration);
}

TEST_F(UnmanagedUsbPeripheralReadyTest, FunctionNodeUnbindInHostConnectedState) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients = TransitionToPeripheralReady();
  ASSERT_OK(function_clients);

  // Connect host.
  auto connected_res = this->dci()->SetConnected(true);
  ASSERT_TRUE(connected_res.ok()) << connected_res.FormatDescription();
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  // Simulate function node unbind.
  SimulateFunctionUnbind({"function-000"});

  // Peripheral should go offline and wait for functions.
  WaitUntilState(UsbPeripheral::DeviceState::kWaitForFunctionBind);

  // Controller should be stopped.
  ExpectControllerStarted(false);
}

TEST_F(UnmanagedUsbPeripheralReadyTest, CoordinatedCompositeTeardown) {
  // 1. Setup a multi-function composite device profile matching real watch configurations
  usb_peripheral_config::Config config;
  config.functions() = {"cdc", "test"};
  StartDriverWithConfig(config);

  auto function_clients = TransitionToPeripheralReady(2);
  ASSERT_OK(function_clients);
  auto remaining_fake = function_clients.value().fakes[1];
  ASSERT_NE(remaining_fake, nullptr);

  // Connect host and configure the composite device.
  auto connected_res = this->dci()->SetConnected(true);
  ASSERT_TRUE(connected_res.ok()) << connected_res.FormatDescription();
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  fuchsia_hardware_usb_descriptor::wire::UsbSetup set_config = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 0,
  };
  auto set_res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(set_res.ok()) << set_res.FormatDescription();
  ASSERT_TRUE(set_res->is_ok());

  std::mutex completer_lock;
  std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> deferred_unconfigure;
  auto callback_cleanup =
      fit::defer([&]() { remaining_fake->set_on_set_configured_async(nullptr); });
  remaining_fake->set_on_set_configured_async(
      [&](bool configured, FakeUsbFunction::SetConfiguredCompleterAsync completer) {
        if (!configured) {
          std::lock_guard lock(completer_lock);
          deferred_unconfigure.emplace(std::move(completer));
        } else {
          completer.ReplySuccess();
        }
      });

  // 2. Simulate unsolicited unbind on function-000 while function-001's unconfigure is held.
  SimulateFunctionUnbind({"function-000"});
  auto completer_cleanup = fit::defer([&]() {
    std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> completer_to_run;
    {
      std::lock_guard lock(completer_lock);
      completer_to_run = std::move(deferred_unconfigure);
      deferred_unconfigure.reset();
    }
    if (completer_to_run.has_value()) {
      completer_to_run->ReplySuccess();
    }
  });

  // Peripheral must enter kUnregisteringFunction and keep DCI running until function-001
  // finishes SetConfigured(false).
  dut().runtime().RunUntil([&]() {
    std::lock_guard lock(completer_lock);
    return deferred_unconfigure.has_value();
  });
  ExpectState(UsbPeripheral::DeviceState::kUnregisteringFunction);
  ExpectControllerStarted(true);

  completer_cleanup.call();
  SimulateFunctionUnbind({"function-001"});

  // 3. STATE AND TOPOLOGY VERIFICATION:
  // Once unconfigure drains, the controller stops and transitions to kWaitForFunctionBind.
  WaitUntilState(UsbPeripheral::DeviceState::kWaitForFunctionBind);
  ExpectControllerStarted(false);
  dut().runtime().RunUntilIdle();
}

TEST_F(UnmanagedUsbPeripheralReadyTest, FaultyFunctionNodeUnbindReset) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients = TransitionToPeripheralReady();
  ASSERT_OK(function_clients);

  auto fake_events = std::make_shared<FakeEvents>();
  this->RegisterFakeEvents(fake_events);

  // Simulate repeated node unbinds.
  for (int i = 0; i < 10; i++) {
    SimulateFunctionUnbind({"function-000"});

    WaitUntilState(UsbPeripheral::DeviceState::kWaitForFunctionBind);
    ExpectControllerStarted(false);
    WaitUntilChildNodeCount(0);

    // Restore again by re-configuring.
    {
      auto peripheral_client = ConnectPeripheral();
      ASSERT_OK(peripheral_client);

      auto clear_res = peripheral_client.value()->ClearFunctions();
      ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();

      fperipheral::wire::DeviceDescriptor device_desc = CreateTestDeviceDescriptor();

      fidl::Arena arena;
      auto configs = CreateTestFunctionDescriptors(arena);

      auto set_config_res = peripheral_client.value()->SetConfiguration(device_desc, configs);
      ASSERT_TRUE(set_config_res.ok()) << set_config_res.FormatDescription();
      ASSERT_TRUE(set_config_res->is_ok()) << zx_status_get_string(set_config_res->error_value());

      auto function_clients = TransitionToPeripheralReady();
      ASSERT_OK(function_clients);
    }
  }

  fake_events->WaitUntilCleared(this->dut().runtime());
}

TEST_F(UnmanagedUsbPeripheralReadyTest, CheckAndStartControllerGuard) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients = TransitionToPeripheralReady();
  ASSERT_OK(function_clients);

  // Verify initial state.
  this->dut().RunInDriverContext([&](UsbPeripheral& peripheral) {
    EXPECT_EQ(peripheral.SnapshotState(), UsbPeripheral::DeviceState::kPeripheralReady);
  });

  // Call CheckAndStartController again to verify it is an idempotent no-op when the controller
  // has already started (state is not kWaitForFunctionBind).
  this->dut().RunInDriverContext([&](UsbPeripheral& peripheral) {
    // This should do nothing and return ZX_OK because state is not kWaitForFunctionBind.
    bool called = false;
    zx_status_t status = ZX_ERR_INTERNAL;
    peripheral.CheckAndStartController([&](zx_status_t s) {
      called = true;
      status = s;
    });
    EXPECT_TRUE(called);
    EXPECT_OK(status);
  });

  // Verify state is still kPeripheralReady.
  this->dut().RunInDriverContext([&](UsbPeripheral& peripheral) {
    EXPECT_EQ(peripheral.SnapshotState(), UsbPeripheral::DeviceState::kPeripheralReady);
  });
}

TEST_F(UnmanagedUsbPeripheralTest, UnconfiguredRequestTests) {
  ASSERT_NO_FATAL_FAILURE(StartDriverWithConfig(usb_peripheral_config::Config{}));

  // 1. Test Control request with fdescriptor::RequestRecipient::kInterface before configuration.
  {
    fdescriptor::wire::UsbSetup setup = {
        .bm_request_type = fdescriptor::EndpointDirection::kIn |
                           fdescriptor::RequestType::kStandard |
                           fdescriptor::RequestRecipient::kInterface,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus),
        .w_value = 0,
        .w_index = 0,
        .w_length = 2,
    };

    auto res = dci()->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), ZX_ERR_BAD_STATE);
  }

  // 1b. Test GET_STATUS for fdescriptor::RequestRecipient::kDevice before configuration.
  {
    fdescriptor::wire::UsbSetup setup = {
        .bm_request_type = fdescriptor::kStandardDeviceRequestIn,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus),
        .w_value = 0,
        .w_index = 0,
        .w_length = 2,
    };

    auto res = dci()->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_ok());
    ASSERT_EQ(res->value()->read.size(), 2u);
    EXPECT_EQ(res->value()->read[0] & fdescriptor::kDeviceStatusSelfPowered,
              fdescriptor::kDeviceStatusSelfPowered);
    EXPECT_EQ(res->value()->read[1], 0);
  }

  // 1c. Test GET_STATUS for fdescriptor::RequestRecipient::kEndpoint (EP0 w_index=0) before
  // configuration.
  {
    fdescriptor::wire::UsbSetup setup = {
        .bm_request_type = fdescriptor::EndpointDirection::kIn |
                           fdescriptor::RequestType::kStandard |
                           fdescriptor::RequestRecipient::kEndpoint,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus),
        .w_value = 0,
        .w_index = 0,
        .w_length = 2,
    };

    auto res = dci()->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_ok());
    ASSERT_EQ(res->value()->read.size(), 2u);
    EXPECT_EQ(res->value()->read[0], 0);
    EXPECT_EQ(res->value()->read[1], 0);
  }

  // 1d. Test GET_STATUS for fdescriptor::RequestRecipient::kEndpoint (non-zero w_index=1) before
  // configuration.
  {
    fdescriptor::wire::UsbSetup setup = {
        .bm_request_type = fdescriptor::EndpointDirection::kIn |
                           fdescriptor::RequestType::kStandard |
                           fdescriptor::RequestRecipient::kEndpoint,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus),
        .w_value = 0,
        .w_index = 1,
        .w_length = 2,
    };

    auto res = dci()->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), ZX_ERR_BAD_STATE);
  }

  // 1e. Test SET_FEATURE(fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt)) on
  // non-zero w_index=1 before configuration.
  {
    fdescriptor::wire::UsbSetup setup = {
        .bm_request_type = fdescriptor::EndpointDirection::kOut |
                           fdescriptor::RequestType::kStandard |
                           fdescriptor::RequestRecipient::kEndpoint,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetFeature),
        .w_value = fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt),
        .w_index = 1,
        .w_length = 0,
    };

    auto res = dci()->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), ZX_ERR_BAD_STATE);
  }

  // 1f. Test CLEAR_FEATURE(fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt)) on
  // non-zero w_index=1 before configuration.
  {
    fdescriptor::wire::UsbSetup setup = {
        .bm_request_type = fdescriptor::EndpointDirection::kOut |
                           fdescriptor::RequestType::kStandard |
                           fdescriptor::RequestRecipient::kEndpoint,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature),
        .w_value = fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt),
        .w_index = 1,
        .w_length = 0,
    };

    auto res = dci()->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), ZX_ERR_BAD_STATE);
  }

  // 2. Test SetInterface (via CommonControl) before configuration.
  {
    fdescriptor::wire::UsbSetup setup = {
        .bm_request_type = fdescriptor::EndpointDirection::kOut |
                           fdescriptor::RequestType::kStandard |
                           fdescriptor::RequestRecipient::kInterface,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface),
        .w_value = 1,  // alt setting
        .w_index = 0,  // interface
        .w_length = 0,
    };

    auto res = dci()->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), ZX_ERR_BAD_STATE);
  }

  // 3. Test SetConfiguration with invalid index (1) when 0 configs exist.
  {
    fdescriptor::wire::UsbSetup setup = {
        .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
        .w_value = 1,  // config 1
        .w_index = 0,
        .w_length = 0,
    };

    auto res = dci()->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), ZX_ERR_INVALID_ARGS);
  }

  // 4. Test SetConfiguration with 0 (unconfigure) when 0 configs exist.
  {
    fdescriptor::wire::UsbSetup setup = {
        .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
        .w_value = 0,  // config 0
        .w_index = 0,
        .w_length = 0,
    };

    auto res = dci()->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_ok());
  }

  // 5. Test GET_DESCRIPTOR(fdescriptor::DescriptorType::kBos) behavior across USB versions on
  // unconfigured device.
  {
    fdescriptor::wire::UsbSetup setup = {
        .bm_request_type = fdescriptor::kStandardDeviceRequestIn,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
        .w_value = usb_descriptor_w_value(fdescriptor::DescriptorType::kBos),
        .w_index = 0,
        .w_length = sizeof(usb_bos_descriptor_t),
    };

    // Stalls for USB 2.0.
    this->dut().RunInDriverContext(
        [](UsbPeripheral& driver) { driver.SetBcdUsbForTesting(USB_2_0); });
    auto res_2_0 = dci()->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res_2_0.ok()) << res_2_0.FormatDescription();
    ASSERT_TRUE(res_2_0->is_error());
    EXPECT_EQ(res_2_0->error_value(), ZX_ERR_NOT_SUPPORTED);

    // Succeeds for USB 2.1.
    this->dut().RunInDriverContext(
        [](UsbPeripheral& driver) { driver.SetBcdUsbForTesting(USB_2_1); });
    auto res_2_1 = dci()->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res_2_1.ok()) << res_2_1.FormatDescription();
    ASSERT_TRUE(res_2_1->is_ok());

    // Succeeds for USB 3.1.
    this->dut().RunInDriverContext(
        [](UsbPeripheral& driver) { driver.SetBcdUsbForTesting(USB_3_1); });
    auto res_3_1 = dci()->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res_3_1.ok()) << res_3_1.FormatDescription();
    ASSERT_TRUE(res_3_1->is_ok());

    // Non-zero descriptor index ((wValue & 0xFF) != 0) must stall.
    setup.w_value = usb_descriptor_w_value(fdescriptor::DescriptorType::kBos, 1);
    setup.w_index = 0;
    auto res_inv_idx = dci()->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res_inv_idx.ok()) << res_inv_idx.FormatDescription();
    ASSERT_TRUE(res_inv_idx->is_error());
    EXPECT_EQ(res_inv_idx->error_value(), ZX_ERR_NOT_SUPPORTED);

    // Non-zero w_index must stall.
    setup.w_value = usb_descriptor_w_value(fdescriptor::DescriptorType::kBos);
    setup.w_index = 1;
    auto res_inv_widx = dci()->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res_inv_widx.ok()) << res_inv_widx.FormatDescription();
    ASSERT_TRUE(res_inv_widx->is_error());
    EXPECT_EQ(res_inv_widx->error_value(), ZX_ERR_NOT_SUPPORTED);
  }
}

TEST_F(UnmanagedUsbPeripheralReadyTest, InvalidConfigurationTest) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients = TransitionToPeripheralReady();
  ASSERT_OK(function_clients);

  // Test SetConfiguration with invalid index (2) when 1 config exists.
  {
    fdescriptor::wire::UsbSetup setup = {
        .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
        .w_value = 2,  // config 2 (invalid)
        .w_index = 0,
        .w_length = 0,
    };

    auto res = dci()->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), ZX_ERR_INVALID_ARGS);
  }
}

TEST_F(UnmanagedUsbPeripheralReadyTest, ConfiguredGetStatusTests) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients = TransitionToPeripheralReady();
  ASSERT_OK(function_clients);

  // Transition to configured state (configuration 1).
  {
    fdescriptor::wire::UsbSetup setup = {
        .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
        .w_value = 1,
        .w_index = 0,
        .w_length = 0,
    };
    auto res = dci()->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_ok());
  }

  // 1. Test GET_STATUS for fdescriptor::RequestRecipient::kDevice in configured state.
  {
    fdescriptor::wire::UsbSetup setup = {
        .bm_request_type = fdescriptor::kStandardDeviceRequestIn,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus),
        .w_value = 0,
        .w_index = 0,
        .w_length = 2,
    };
    auto res = dci()->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_ok());
    ASSERT_EQ(res->value()->read.size(), 2u);
    EXPECT_EQ(res->value()->read[0] & fdescriptor::kDeviceStatusSelfPowered,
              fdescriptor::kDeviceStatusSelfPowered);
    EXPECT_EQ(res->value()->read[1], 0);
  }

  // 2. Test GET_STATUS for fdescriptor::RequestRecipient::kInterface (valid interface 0) in
  // configured state.
  {
    fdescriptor::wire::UsbSetup setup = {
        .bm_request_type = fdescriptor::EndpointDirection::kIn |
                           fdescriptor::RequestType::kStandard |
                           fdescriptor::RequestRecipient::kInterface,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus),
        .w_value = 0,
        .w_index = 0,  // interface 0
        .w_length = 2,
    };
    auto res = dci()->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_ok());
    ASSERT_EQ(res->value()->read.size(), 2u);
    EXPECT_EQ(res->value()->read[0], 0);
    EXPECT_EQ(res->value()->read[1], 0);
  }

  // 3. Test GET_STATUS for fdescriptor::RequestRecipient::kInterface (invalid interface 5) in
  // configured state.
  {
    fdescriptor::wire::UsbSetup setup = {
        .bm_request_type = fdescriptor::EndpointDirection::kIn |
                           fdescriptor::RequestType::kStandard |
                           fdescriptor::RequestRecipient::kInterface,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus),
        .w_value = 0,
        .w_index = 5,  // out of range
        .w_length = 2,
    };
    auto res = dci()->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), ZX_ERR_OUT_OF_RANGE);
  }

  // 4. Test GET_STATUS for fdescriptor::RequestRecipient::kEndpoint (EP0 control endpoint) in
  // configured state.
  {
    fdescriptor::wire::UsbSetup setup = {
        .bm_request_type = fdescriptor::EndpointDirection::kIn |
                           fdescriptor::RequestType::kStandard |
                           fdescriptor::RequestRecipient::kEndpoint,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus),
        .w_value = 0,
        .w_index = 0,  // EP0
        .w_length = 2,
    };
    auto res = dci()->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_ok());
    ASSERT_EQ(res->value()->read.size(), 2u);
    EXPECT_EQ(res->value()->read[0], 0);
    EXPECT_EQ(res->value()->read[1], 0);
  }

  // 5. Test GET_STATUS for fdescriptor::RequestRecipient::kEndpoint (valid EP 0x81) initially not
  // halted.
  {
    fdescriptor::wire::UsbSetup setup = {
        .bm_request_type = fdescriptor::EndpointDirection::kIn |
                           fdescriptor::RequestType::kStandard |
                           fdescriptor::RequestRecipient::kEndpoint,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus),
        .w_value = 0,
        .w_index = 0x81,
        .w_length = 2,
    };
    auto res = dci()->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_ok());
    ASSERT_EQ(res->value()->read.size(), 2u);
    EXPECT_EQ(res->value()->read[0], 0);
    EXPECT_EQ(res->value()->read[1], 0);
  }

  // 6. Test SET_FEATURE(fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt)) on EP 0x81
  // and verify GET_STATUS reflects stall.
  {
    fdescriptor::wire::UsbSetup set_halt = {
        .bm_request_type = fdescriptor::EndpointDirection::kOut |
                           fdescriptor::RequestType::kStandard |
                           fdescriptor::RequestRecipient::kEndpoint,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetFeature),
        .w_value = fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt),
        .w_index = 0x81,
        .w_length = 0,
    };
    auto res_set = dci()->Control(set_halt, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res_set.ok()) << res_set.FormatDescription();
    ASSERT_TRUE(res_set->is_ok());

    fdescriptor::wire::UsbSetup get_status = {
        .bm_request_type = fdescriptor::EndpointDirection::kIn |
                           fdescriptor::RequestType::kStandard |
                           fdescriptor::RequestRecipient::kEndpoint,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus),
        .w_value = 0,
        .w_index = 0x81,
        .w_length = 2,
    };
    auto res_get = dci()->Control(get_status, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res_get.ok()) << res_get.FormatDescription();
    ASSERT_TRUE(res_get->is_ok());
    ASSERT_EQ(res_get->value()->read.size(), 2u);
    EXPECT_EQ(res_get->value()->read[0], 1);  // halted
    EXPECT_EQ(res_get->value()->read[1], 0);

    // Clear feature back to not halted.
    fdescriptor::wire::UsbSetup clear_halt = {
        .bm_request_type = fdescriptor::EndpointDirection::kOut |
                           fdescriptor::RequestType::kStandard |
                           fdescriptor::RequestRecipient::kEndpoint,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature),
        .w_value = fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt),
        .w_index = 0x81,
        .w_length = 0,
    };
    auto res_clear = dci()->Control(clear_halt, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res_clear.ok()) << res_clear.FormatDescription();
    ASSERT_TRUE(res_clear->is_ok());

    auto res_get2 = dci()->Control(get_status, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res_get2.ok()) << res_get2.FormatDescription();
    ASSERT_TRUE(res_get2->is_ok());
    ASSERT_EQ(res_get2->value()->read.size(), 2u);
    EXPECT_EQ(res_get2->value()->read[0], 0);  // cleared
    EXPECT_EQ(res_get2->value()->read[1], 0);
  }

  // 7. Malformed standard GET_STATUS (Device, Interface, Endpoint), SET_FEATURE, CLEAR_FEATURE,
  // and unhandled standard endpoint requests must fail without forwarding to the function driver.
  struct MalformedControlCase {
    std::string_view label;
    fdescriptor::wire::UsbSetup setup;
    std::vector<uint8_t> write_data;
    zx_status_t expected_err;
  };
  const uint8_t kGetStatus = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus);
  const uint8_t kClearFeature = fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature);
  const uint8_t kSetFeature = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetFeature);
  const uint8_t kSynchFrame = fidl::ToUnderlying(fdescriptor::StandardRequest::kSynchFrame);
  const uint16_t kEpHalt = fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt);

  const std::vector<MalformedControlCase> kMalformedCases = {
      {"Device GET_STATUS non-zero wValue",
       {fdescriptor::kStandardDeviceRequestIn, kGetStatus, 1, 0, 2},
       {},
       ZX_ERR_INVALID_ARGS},
      {"Device GET_STATUS non-zero wIndex",
       {fdescriptor::kStandardDeviceRequestIn, kGetStatus, 0, 1, 2},
       {},
       ZX_ERR_INVALID_ARGS},
      {"Device GET_STATUS short wLength",
       {fdescriptor::kStandardDeviceRequestIn, kGetStatus, 0, 0, 1},
       {},
       ZX_ERR_INVALID_ARGS},
      {"Device GET_STATUS long wLength",
       {fdescriptor::kStandardDeviceRequestIn, kGetStatus, 0, 0, 3},
       {},
       ZX_ERR_INVALID_ARGS},
      {"Interface GET_STATUS non-zero wValue",
       {kStandardInterfaceIn, kGetStatus, 1, 0, 2},
       {},
       ZX_ERR_INVALID_ARGS},
      {"Interface GET_STATUS high wIndex byte",
       {kStandardInterfaceIn, kGetStatus, 0, 0x0100, 2},
       {},
       ZX_ERR_INVALID_ARGS},
      {"Interface GET_STATUS invalid wLength",
       {kStandardInterfaceIn, kGetStatus, 0, 0, 1},
       {},
       ZX_ERR_INVALID_ARGS},
      {"Endpoint GET_STATUS high wIndex byte",
       {kStandardEndpointIn, kGetStatus, 0, 0x0181, 2},
       {},
       ZX_ERR_INVALID_ARGS},
      {"Endpoint GET_STATUS reserved ep_addr bits",
       {kStandardEndpointIn, kGetStatus, 0, 0xA1, 2},
       {},
       ZX_ERR_INVALID_ARGS},
      {"Endpoint GET_STATUS non-zero wValue",
       {kStandardEndpointIn, kGetStatus, 1, 0x81, 2},
       {},
       ZX_ERR_INVALID_ARGS},
      {"Endpoint GET_STATUS invalid wLength",
       {kStandardEndpointIn, kGetStatus, 0, 0x81, 1},
       {},
       ZX_ERR_INVALID_ARGS},
      {"Endpoint SET_FEATURE(ENDPOINT_HALT) on EP0 OUT",
       {kStandardEndpointOut, kSetFeature, kEpHalt, 0x00, 0},
       {},
       ZX_ERR_NOT_SUPPORTED},
      {"Endpoint SET_FEATURE(ENDPOINT_HALT) on EP0 IN",
       {kStandardEndpointOut, kSetFeature, kEpHalt, 0x80, 0},
       {},
       ZX_ERR_NOT_SUPPORTED},
      {"Endpoint SET_FEATURE(ENDPOINT_HALT) non-zero wLength",
       {kStandardEndpointOut, kSetFeature, kEpHalt, 0x81, 1},
       {0},
       ZX_ERR_INVALID_ARGS},
      {"Endpoint SET_FEATURE invalid selector",
       {kStandardEndpointOut, kSetFeature, 0xFF, 0x81, 0},
       {},
       ZX_ERR_INVALID_ARGS},
      {"Endpoint CLEAR_FEATURE invalid selector",
       {kStandardEndpointOut, kClearFeature, 0xFF, 0x81, 0},
       {},
       ZX_ERR_INVALID_ARGS},
      {"Endpoint CLEAR_FEATURE non-zero wLength",
       {kStandardEndpointOut, kClearFeature, kEpHalt, 0x81, 1},
       {0},
       ZX_ERR_INVALID_ARGS},
      {"Endpoint wrong-direction OUT GET_STATUS",
       {kStandardEndpointOut, kGetStatus, 0, 0x81, 2},
       {0, 0},
       ZX_ERR_NOT_SUPPORTED},
      {"Endpoint wrong-direction IN SET_FEATURE",
       {kStandardEndpointIn, kSetFeature, kEpHalt, 0x81, 0},
       {},
       ZX_ERR_NOT_SUPPORTED},
      {"Endpoint wrong-direction IN CLEAR_FEATURE",
       {kStandardEndpointIn, kClearFeature, kEpHalt, 0x81, 0},
       {},
       ZX_ERR_NOT_SUPPORTED},
      {"Endpoint unhandled standard SYNCH_FRAME",
       {kStandardEndpointIn, kSynchFrame, 0, 0x81, 2},
       {},
       ZX_ERR_NOT_SUPPORTED},
  };
  for (const auto& tc : kMalformedCases) {
    SCOPED_TRACE(tc.label);
    std::vector<uint8_t> write_buf = tc.write_data;
    fidl::Arena arena;
    auto res =
        dci().buffer(arena)->Control(tc.setup, fidl::VectorView<uint8_t>::FromExternal(write_buf));
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_error());
    EXPECT_STATUS(res->error_value(), tc.expected_err);
  }
  EXPECT_FALSE(function_clients->fakes[0]->control_called());
}

TEST_F(UnmanagedUsbPeripheralReadyTest, SetConfigurationClearsEndpointHalt) {
  // Validates that calling SET_CONFIGURATION resets the halt status of all endpoints
  // to not halted, as mandated by USB 2.0 Specification Section 9.4.7:
  // "The SetConfiguration() request... causes the halt status of each endpoint to be
  // reset to not halted".
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients = TransitionToPeripheralReady();
  ASSERT_OK(function_clients);

  // Transition to configured state (configuration 1).
  {
    fdescriptor::wire::UsbSetup setup = {
        .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
        .w_value = 1,
        .w_index = 0,
        .w_length = 0,
    };
    fidl::Arena arena;
    auto res = dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_ok());
  }

  // Set endpoint halt on EP 0x81.
  {
    fdescriptor::wire::UsbSetup set_halt = {
        .bm_request_type = kStandardEndpointOut,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetFeature),
        .w_value = fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt),
        .w_index = 0x81,
        .w_length = 0,
    };
    fidl::Arena arena;
    auto res_set = dci().buffer(arena)->Control(set_halt, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res_set.ok()) << res_set.FormatDescription();
    ASSERT_TRUE(res_set->is_ok());
  }

  // Verify endpoint 0x81 is halted via GET_STATUS.
  fdescriptor::wire::UsbSetup get_status = {
      .bm_request_type = kStandardEndpointIn,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus),
      .w_value = 0,
      .w_index = 0x81,
      .w_length = 2,
  };
  {
    fidl::Arena arena;
    auto res_get = dci().buffer(arena)->Control(get_status, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res_get.ok()) << res_get.FormatDescription();
    ASSERT_TRUE(res_get->is_ok());
    ASSERT_EQ(res_get->value()->read.size(), 2u);
    EXPECT_EQ(res_get->value()->read[0], 1);  // halted
    EXPECT_EQ(res_get->value()->read[1], 0);
  }

  // Re-issue SET_CONFIGURATION (configuration 1).
  {
    fdescriptor::wire::UsbSetup setup = {
        .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
        .w_value = 1,
        .w_index = 0,
        .w_length = 0,
    };
    fidl::Arena arena;
    auto res = dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_ok());
  }

  // Verify endpoint halt was cleared by SET_CONFIGURATION per USB 2.0 § 9.4.7.
  {
    fidl::Arena arena;
    auto res_get = dci().buffer(arena)->Control(get_status, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res_get.ok()) << res_get.FormatDescription();
    ASSERT_TRUE(res_get->is_ok());
    ASSERT_EQ(res_get->value()->read.size(), 2u);
    EXPECT_EQ(res_get->value()->read[0], 0);  // halt must be cleared
    EXPECT_EQ(res_get->value()->read[1], 0);
  }
}

TEST_F(UnmanagedUsbPeripheralReadyTest, GetInterfaceReturnsCurrentAlternateSetting) {
  // Validates standard GET_INTERFACE (bRequest = 0x0A) request for an active interface
  // per USB 2.0 Specification Section 9.4.4. A device must return a 1-byte value specifying
  // the current alternate setting for the specified interface.
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients = TransitionToPeripheralReady();
  ASSERT_OK(function_clients);

  // Transition to configured state.
  {
    fdescriptor::wire::UsbSetup setup = {
        .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
        .w_value = 1,
        .w_index = 0,
        .w_length = 0,
    };
    fidl::Arena arena;
    auto res = dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_ok());
  }

  fdescriptor::wire::UsbSetup setup = {
      .bm_request_type = kStandardInterfaceIn,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetInterface),
      .w_value = 0,
      .w_index = 0,  // Interface 0
      .w_length = 1,
  };
  fidl::Arena arena;
  auto result = dci().buffer(arena)->Control(setup, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(result.ok()) << result.FormatDescription();
  ASSERT_TRUE(result->is_ok());
  auto& resp = result->value()->read;
  ASSERT_EQ(resp.size(), 1u);
  EXPECT_EQ(resp[0], 0);  // Alternate setting 0
}

TEST_F(UnmanagedUsbPeripheralReadyTest, SetInterfaceClearsEndpointHalt) {
  // Validates standard SET_INTERFACE (bRequest = 0x0B) request for an interface
  // per USB 2.0 Specification Section 9.4.5:
  // "A SetInterface request for an interface resets the halt status of each endpoint
  // associated with that interface to not halted."
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients = TransitionToPeripheralReady();
  ASSERT_OK(function_clients);

  // Transition to configured state (configuration 1).
  {
    fdescriptor::wire::UsbSetup setup = {
        .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
        .w_value = 1,
        .w_index = 0,
        .w_length = 0,
    };
    auto res = dci()->Control(setup, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_ok());
  }

  // Set endpoint halt on EP 0x81 (allocated to interface 0).
  {
    fdescriptor::wire::UsbSetup set_halt = {
        .bm_request_type = kStandardEndpointOut,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetFeature),
        .w_value = fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt),
        .w_index = 0x81,
        .w_length = 0,
    };
    auto res_set = dci()->Control(set_halt, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res_set.ok()) << res_set.FormatDescription();
    ASSERT_TRUE(res_set->is_ok());
  }

  // Verify endpoint 0x81 is halted via GET_STATUS.
  fdescriptor::wire::UsbSetup get_status = {
      .bm_request_type = kStandardEndpointIn,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus),
      .w_value = 0,
      .w_index = 0x81,
      .w_length = 2,
  };
  {
    auto res_get = dci()->Control(get_status, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res_get.ok()) << res_get.FormatDescription();
    ASSERT_TRUE(res_get->is_ok());
    ASSERT_EQ(res_get->value()->read.size(), 2u);
    EXPECT_EQ(res_get->value()->read[0], 1);  // halted
    EXPECT_EQ(res_get->value()->read[1], 0);
  }

  // Issue SET_INTERFACE for Interface 0, Alternate Setting 0.
  {
    fdescriptor::wire::UsbSetup set_iface = {
        .bm_request_type = kStandardInterfaceOut,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface),
        .w_value = 0,  // Alternate setting 0
        .w_index = 0,  // Interface 0
        .w_length = 0,
    };
    auto res_iface = dci()->Control(set_iface, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res_iface.ok()) << res_iface.FormatDescription();
    ASSERT_TRUE(res_iface->is_ok());
  }

  // Verify endpoint halt was cleared by SET_INTERFACE per USB 2.0 § 9.4.5.
  {
    auto res_get = dci()->Control(get_status, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res_get.ok()) << res_get.FormatDescription();
    ASSERT_TRUE(res_get->is_ok());
    ASSERT_EQ(res_get->value()->read.size(), 2u);
    EXPECT_EQ(res_get->value()->read[0], 0);  // halt must be cleared
    EXPECT_EQ(res_get->value()->read[1], 0);
  }

  // Verify that mock DCI EndpointClearStall was invoked for hardware halt clearing.
  this->dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    const auto& clear_stalls = env.dci().clear_stalls();
    EXPECT_NE(std::find(clear_stalls.begin(), clear_stalls.end(), 0x81), clear_stalls.end());
  });

  // Verify SET_INTERFACE does not record a stall-cleared inspect event when the endpoint was not
  // stalled.
  const std::string clear_event = "endpoint 0x81 stall cleared";
  const size_t clear_events_after_stalled = CountDciInspectEvents(clear_event);
  EXPECT_EQ(clear_events_after_stalled, 1u);
  {
    fdescriptor::wire::UsbSetup set_iface = {
        .bm_request_type = kStandardInterfaceOut,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface),
        .w_value = 0,
        .w_index = 0,
        .w_length = 0,
    };
    auto res_iface = dci()->Control(set_iface, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res_iface.ok()) << res_iface.FormatDescription();
    ASSERT_TRUE(res_iface->is_ok());
  }
  EXPECT_EQ(CountDciInspectEvents(clear_event), clear_events_after_stalled);

  // Verify SET_INTERFACE clears tracked halt state even when DCI EndpointClearStall fails.
  {
    auto stall_res = function_clients->clients[0]->EndpointSetStall(0x81);
    ASSERT_TRUE(stall_res.ok()) << stall_res.FormatDescription();
    ASSERT_OK(stall_res.value());
  }
  ASSERT_NO_FATAL_FAILURE(ExpectEndpointHalted(0x81, true, "re-stalled before failing clear"));
  auto dci_cleanup = fit::defer([this]() {
    this->dut().RunInEnvironmentTypeContext(
        [](UsbPeripheralTestEnvironment& env) { env.dci().fail_stall_.store(false); });
  });
  this->dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().fail_stall_.store(true); });
  {
    fdescriptor::wire::UsbSetup set_iface = {
        .bm_request_type = kStandardInterfaceOut,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface),
        .w_value = 0,
        .w_index = 0,
        .w_length = 0,
    };
    auto res_iface = dci()->Control(set_iface, fidl::VectorView<uint8_t>());
    ASSERT_TRUE(res_iface.ok()) << res_iface.FormatDescription();
    ASSERT_TRUE(res_iface->is_ok());
  }
  dci_cleanup.call();
  EXPECT_EQ(CountDciInspectEvents(clear_event), clear_events_after_stalled);
  ASSERT_NO_FATAL_FAILURE(ExpectEndpointHalted(0x81, false, "cleared despite DCI failure"));
}

TEST_F(UnmanagedUsbPeripheralReadyTest, StartControllerFailsFromDci) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  // Tell DCI mock to fail StartController.
  this->dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().fail_start_.store(true); });

  auto res = TransitionToPeripheralReady();
  ASSERT_TRUE(res.is_error());
  EXPECT_STATUS(res.error_value(), ZX_ERR_IO_NOT_PRESENT);

  // Verify state stays at kWaitForFunctionBind since configuration failed to start the controller.
  ExpectState(UsbPeripheral::DeviceState::kWaitForFunctionBind);
  ExpectControllerStarted(false);
}

TEST_F(UnmanagedUsbPeripheralReadyTest, StopControllerFailsFromDci) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  // Successfully configure and transition to peripheral ready first.
  auto res = TransitionToPeripheralReady();
  ASSERT_OK(res);

  // Tell DCI mock to fail StopController.
  this->dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().fail_stop_.store(true); });

  // Call ClearFunctions. Even though StopController fails, it should still succeed
  // and teardown the functions to kNoConfiguration state.
  auto client = this->Client();

  zx::result endpoints = fidl::CreateEndpoints<fperipheral::Events>();
  ASSERT_OK(endpoints);

  FakeEvents fake_events;
  fake_events.Bind(std::move(endpoints->server));

  auto set_listener_res = client->SetStateChangeListener(std::move(endpoints->client));
  ASSERT_TRUE(set_listener_res.ok()) << set_listener_res.FormatDescription();

  auto clear_res = client->ClearFunctions();
  ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();

  fake_events.WaitUntilCleared(this->dut().runtime());
  fake_events.Unbind();

  // Verify we successfully cleaned up and reached kNoConfiguration.
  ExpectState(UsbPeripheral::DeviceState::kNoConfiguration);
  // DCI stop failed, so from fake DCI's point of view, it is still started.
  ExpectControllerStarted(true);

  // Reset failure flag and manually set controller_started to false to allow clean teardown in
  // TearDown()
  this->dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    env.dci().fail_stop_.store(false);
    env.dci().set_controller_started(false);
  });
}

TEST_F(UsbPeripheralReadyTest, ActiveFunctionsCountTracking) {
  // Initially in kPeripheralReady with 1 function from SetUp().
  size_t active_count = dut().RunInDriverContext<size_t>([](UsbPeripheral& peripheral) {
    return UsbPeripheralTestHelper::active_functions_count(peripheral);
  });
  EXPECT_EQ(1u, active_count);

  // Simulate function node unbind.
  SimulateFunctionUnbind({"function-000"});
  WaitUntilChildNodeCount(0);
  WaitUntilState(UsbPeripheral::DeviceState::kWaitForFunctionBind);

  active_count = dut().RunInDriverContext<size_t>([](UsbPeripheral& peripheral) {
    return UsbPeripheralTestHelper::active_functions_count(peripheral);
  });
  EXPECT_EQ(0u, active_count);
}

TEST_F(UnmanagedUsbPeripheralReadyTest, LateFunctionClearedCallbackIgnoredByGenerationFence) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  // Generation 0 Setup (initial configuration)
  auto function_clients_res = TransitionToPeripheralReady();
  ASSERT_OK(function_clients_res);

  // Verify that active functions count is 1 for Generation 0.
  size_t active_count = dut().RunInDriverContext<size_t>([](UsbPeripheral& peripheral) {
    return UsbPeripheralTestHelper::active_functions_count(peripheral);
  });
  EXPECT_EQ(1u, active_count);

  auto peripheral_client = ConnectPeripheral();
  ASSERT_OK(peripheral_client);

  // Clear functions to trigger teardown.
  auto clear_res = peripheral_client.value()->ClearFunctions();
  ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();
  dut().runtime().RunUntilIdle();

  // Generation 1 Setup: Re-configure the device to increment config_generation to 1.
  fperipheral::wire::DeviceDescriptor device_desc = CreateTestDeviceDescriptor();
  fidl::Arena arena;
  auto configs = CreateTestFunctionDescriptors(arena);
  auto set_config_res = peripheral_client.value()->SetConfiguration(device_desc, configs);
  ASSERT_TRUE(set_config_res.ok());

  auto function_clients_gen1 = TransitionToPeripheralReady();
  ASSERT_OK(function_clients_gen1);

  // Verify that active functions count is 1 for Generation 1.
  active_count = dut().RunInDriverContext<size_t>([](UsbPeripheral& peripheral) {
    return UsbPeripheralTestHelper::active_functions_count(peripheral);
  });
  EXPECT_EQ(1u, active_count);

  // Direct injection of stale unbind callbacks stamped with Generation 0.
  dut().RunInDriverContext([](UsbPeripheral& peripheral) {
    // Generation 0 is stale (the current generation is 1).
    UsbPeripheralTestHelper::DecrementActiveFunctions(peripheral, 0);
    UsbPeripheralTestHelper::FunctionCleared(peripheral, 0, 0);
  });

  dut().runtime().RunUntilIdle();

  // Assertion: The driver must securely ignore the stale callback.
  active_count = dut().RunInDriverContext<size_t>([](UsbPeripheral& peripheral) {
    return UsbPeripheralTestHelper::active_functions_count(peripheral);
  });
  EXPECT_EQ(1u, active_count);

  // Ensure we didn't accidentally tear down or regress state.
  ExpectState(UsbPeripheral::DeviceState::kPeripheralReady);
}

TEST_F(UnmanagedUsbPeripheralReadyTest, HostDisconnectPowerCutRaceTrap) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients_res = TransitionToPeripheralReady();
  ASSERT_OK(function_clients_res);
  auto function_clients =
      std::make_shared<FunctionClients>(std::move(function_clients_res.value()));

  // The mock function driver in TransitionToPeripheralReady allocates OUT endpoint 1 and IN
  // endpoint 0x81.
  uint8_t ep_addr_out = 1;
  uint8_t ep_addr_in = 0x81;

  // Establish active connection.
  auto connected_res = this->dci()->SetConnected(true);
  ASSERT_TRUE(connected_res.ok());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  std::mutex completer_lock;
  std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> deferred_completer;
  auto completer_cleanup = fit::defer([&]() {
    std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> completer_to_run;
    {
      std::lock_guard lock(completer_lock);
      completer_to_run = std::move(deferred_completer);
      deferred_completer.reset();
    }
    if (completer_to_run.has_value()) {
      completer_to_run->ReplySuccess();
    }
  });
  auto callback_cleanup =
      fit::defer([&]() { function_clients->fakes[0]->set_on_set_configured_async(nullptr); });

  // Intercept SetConfigured(false) on fake function driver and trigger endpoint disable.
  function_clients->fakes[0]->set_on_set_configured_async(
      [&](bool configured, FakeUsbFunction::SetConfiguredCompleterAsync completer) {
        if (!configured) {
          auto res_out = function_clients->clients[0]->DisableEndpoint(ep_addr_out);
          EXPECT_TRUE(res_out.ok());
          if (res_out.ok()) {
            EXPECT_TRUE(res_out->is_ok())
                << "DisableEndpoint OUT failed: " << zx_status_get_string(res_out->error_value());
          }
          auto res_in = function_clients->clients[0]->DisableEndpoint(ep_addr_in);
          EXPECT_TRUE(res_in.ok());
          if (res_in.ok()) {
            EXPECT_TRUE(res_in->is_ok())
                << "DisableEndpoint IN failed: " << zx_status_get_string(res_in->error_value());
          }
          std::lock_guard lock(completer_lock);
          deferred_completer.emplace(std::move(completer));
        } else {
          completer.ReplySuccess();
        }
      });

  // Trigger host disconnect on a background thread because SetConnected(false) is a synchronous
  // FIDL call that blocks until the held SetConfigured(false) completer is resolved by the main
  // test thread.
  std::atomic<bool> disconnect_finished = false;
  auto disconnect_future = std::async(std::launch::async, [&]() {
    auto disconnected_res = this->dci()->SetConnected(false);
    EXPECT_TRUE(disconnected_res.ok());
    disconnect_finished.store(true);
  });

  // Wait for the unconfiguration callback to be invoked and disable endpoints.
  this->dut().runtime().RunUntil([&]() {
    std::lock_guard lock(completer_lock);
    return deferred_completer.has_value();
  });
  this->WaitForDisconnectEventCount(1);
  EXPECT_FALSE(disconnect_finished.load());

  // Verify that endpoints were disabled on DCI.
  std::vector<uint8_t> disabled_endpoints;
  this->dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    disabled_endpoints = env.dci().disabled_endpoints();
  });
  EXPECT_EQ(disabled_endpoints.size(), 2u);

  // Assertion: The peripheral state MUST remain kHostConnected while unconfigure is in-flight,
  // preventing power cuts before endpoints are disabled.
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  // Complete the unconfigure operation.
  completer_cleanup.call();

  // Let the async promise join chain finish.
  disconnect_future.get();
  EXPECT_TRUE(disconnect_finished.load());

  // Verify the driver successfully transitioned back to kPeripheralReady after async teardown.
  WaitUntilState(UsbPeripheral::DeviceState::kPeripheralReady);
}

TEST_F(UnmanagedUsbPeripheralReadyTest, AsynchronousUnconfigureTeardownCompleter) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients_res = TransitionToPeripheralReady();
  ASSERT_OK(function_clients_res);
  auto fake_function = function_clients_res.value().fakes[0];

  // Simulate active VBUS cable plug to transition state to kHostConnected.
  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  // Defer SetConfigured(false) completion to simulate slow network flushes.
  std::mutex completer_lock;
  std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> deferred_completer;
  auto callback_cleanup =
      fit::defer([&]() { fake_function->set_on_set_configured_async(nullptr); });
  fake_function->set_on_set_configured_async(
      [&](bool configured, FakeUsbFunction::SetConfiguredCompleterAsync completer) {
        if (!configured) {
          std::lock_guard lock(completer_lock);
          deferred_completer.emplace(std::move(completer));
        } else {
          completer.ReplySuccess();
        }
      });

  auto peripheral_client = ConnectPeripheral();
  ASSERT_OK(peripheral_client);

  std::atomic<bool> clear_finished = false;
  // Clear functions asynchronously on a background thread. This is necessary because
  // ClearFunctions() is a synchronous FIDL call that blocks waiting for SetConfigured(false)
  // to complete, which is held open by deferred_completer. If called on the main test thread,
  // the test would deadlock before it could assert the in-flight state or reply to the completer.
  auto clear_promise = std::async(std::launch::async, [&]() {
    auto clear_res = peripheral_client.value()->ClearFunctions();
    EXPECT_TRUE(clear_res.ok()) << clear_res.FormatDescription();
    clear_finished.store(true);
  });
  // completer_cleanup is declared after clear_promise so that upon test failure or exception,
  // its destructor runs before ~future() blocks waiting on ClearFunctions().
  auto completer_cleanup = fit::defer([&]() {
    std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> completer_to_run;
    {
      std::lock_guard lock(completer_lock);
      completer_to_run = std::move(deferred_completer);
      deferred_completer.reset();
    }
    if (completer_to_run.has_value()) {
      completer_to_run->ReplySuccess();
    }
  });

  // Block until the background thread fully finishes the SetConfigured(false) callback.
  dut().runtime().RunUntil([&]() {
    std::lock_guard lock(completer_lock);
    return deferred_completer.has_value();
  });

  // Assert that ClearFunctions remains blocked and the hardware controller is kept live
  // while the SetConfigured(false) completer is outstanding.
  EXPECT_FALSE(clear_finished.load());
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { EXPECT_TRUE(env.dci().controller_started()); });

  // Signal logical teardown completion.
  completer_cleanup.call();

  // Process the completion reply and execute hardware shutdown.
  dut().runtime().RunUntil([&]() {
    return dut().RunInEnvironmentTypeContext<bool>(
        [](UsbPeripheralTestEnvironment& env) { return !env.dci().controller_started(); });
  });

  // Assert that ClearFunctions completed and the hardware controller stopped.
  clear_promise.get();
  EXPECT_TRUE(clear_finished);
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { EXPECT_FALSE(env.dci().controller_started()); });
}

TEST_F(UnmanagedUsbPeripheralReadyTest, HostReconnectDuringAsyncUnconfigure) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients_res = TransitionToPeripheralReady();
  ASSERT_OK(function_clients_res);
  auto fake_function = function_clients_res.value().fakes[0];

  // Simulate active VBUS cable plug to transition state to kHostConnected.
  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  // Defer SetConfigured(false) completion to simulate delayed mock teardown.
  std::mutex completer_lock;
  std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> deferred_completer;
  auto completer_cleanup = fit::defer([&]() {
    std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> completer_to_run;
    {
      std::lock_guard lock(completer_lock);
      completer_to_run = std::move(deferred_completer);
      deferred_completer.reset();
    }
    if (completer_to_run.has_value()) {
      completer_to_run->ReplySuccess();
    }
  });
  auto callback_cleanup =
      fit::defer([&]() { fake_function->set_on_set_configured_async(nullptr); });
  fake_function->set_on_set_configured_async(
      [&](bool configured, FakeUsbFunction::SetConfiguredCompleterAsync completer) {
        if (!configured) {
          std::lock_guard lock(completer_lock);
          deferred_completer.emplace(std::move(completer));
        } else {
          completer.ReplySuccess();
        }
      });

  // Trigger a disconnect via DCI on a background thread because SetConnected(false) blocks until
  // the held SetConfigured(false) completer is resolved by the main test thread.
  std::atomic<bool> disconnect_finished = false;
  auto disconnect_future = std::async(std::launch::async, [&]() {
    ASSERT_OK(dci()->SetConnected(false).status());
    disconnect_finished.store(true);
  });

  // Allow the dispatcher to process the SetConnected(false) task and wait for
  // SetConfigured(false) to arrive at the fake function.
  dut().runtime().RunUntil([&]() {
    std::lock_guard lock(completer_lock);
    return deferred_completer.has_value();
  });
  WaitForDisconnectEventCount(1);
  EXPECT_FALSE(disconnect_finished.load());

  // Assertion: The state should still be kHostConnected because the unconfigure
  // promise is currently blocked waiting for the completer.
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  // Before resolving the completer, simulate a rapid cable bounce by reconnecting.
  ASSERT_OK(dci()->SetConnected(true).status());

  // Now resolve the captured completer to allow the async promise join task to finish.
  completer_cleanup.call();

  disconnect_future.get();
  EXPECT_TRUE(disconnect_finished.load());

  // Final Assertion: Verify that the state machine safely caught the reconnection.
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);
}

TEST_F(UnmanagedUsbPeripheralReadyTest,
       RapidDisconnectReconnectDisconnectMaintainsHostConnectedUntilAllPromisesComplete) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients_res = TransitionToPeripheralReady();
  ASSERT_OK(function_clients_res);

  auto fake_function = function_clients_res.value().fakes[0];
  ASSERT_NE(nullptr, fake_function);

  // Connect host to transition to kHostConnected.
  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  // Track all in-flight SetConfigured(false) completers in a vector to ensure no
  // completer is dropped without replying if multiple disconnect events arrive.
  std::mutex completers_lock;
  std::vector<FakeUsbFunction::SetConfiguredCompleterAsync> deferred_completers;
  auto completers_cleanup = fit::defer([&]() {
    std::vector<FakeUsbFunction::SetConfiguredCompleterAsync> completers_to_run;
    {
      std::lock_guard lock(completers_lock);
      completers_to_run = std::move(deferred_completers);
      deferred_completers.clear();
    }
    for (auto& completer : completers_to_run) {
      completer.ReplySuccess();
    }
  });
  auto callback_cleanup =
      fit::defer([&]() { fake_function->set_on_set_configured_async(nullptr); });
  fake_function->set_on_set_configured_async(
      [&](bool configured, FakeUsbFunction::SetConfiguredCompleterAsync completer) {
        if (!configured) {
          std::lock_guard lock(completers_lock);
          deferred_completers.push_back(std::move(completer));
        } else {
          completer.ReplySuccess();
        }
      });

  // Disconnect 1: Starts async unconfigure task 1. Run on a background thread because
  // SetConnected(false) blocks until the held SetConfigured(false) completer is resolved.
  std::atomic<bool> disconnect1_finished = false;
  auto disconnect1_future = std::async(std::launch::async, [&]() {
    ASSERT_OK(dci()->SetConnected(false).status());
    disconnect1_finished.store(true);
  });
  dut().runtime().RunUntil([&]() {
    std::lock_guard lock(completers_lock);
    return !deferred_completers.empty();
  });
  WaitForDisconnectEventCount(1);
  {
    std::lock_guard lock(completers_lock);
    ASSERT_EQ(deferred_completers.size(), 1u);
  }
  EXPECT_FALSE(disconnect1_finished.load());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  // Rapid Reconnect: host connects again.
  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  // Disconnect 2: Rapid bounce back to disconnected. Starts async unconfigure task 2, which joins
  // the in-flight unconfigure started by Disconnect 1. Run on a background thread because
  // SetConnected(false) blocks until the coalesced unconfigure batch completes.
  std::atomic<bool> disconnect2_finished = false;
  auto disconnect2_future = std::async(std::launch::async, [&]() {
    ASSERT_OK(dci()->SetConnected(false).status());
    disconnect2_finished.store(true);
  });
  WaitForDisconnectEventCount(2);
  EXPECT_FALSE(disconnect2_finished.load());

  // Crucial invariant: Disconnect 1's unconfigure promise is STILL in flight on the
  // function driver. Even though Disconnect 2 occurred and connected_ is false,
  // the driver state MUST remain kHostConnected until all promises finish!
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  // Now resolve Disconnect 1's completer.
  completers_cleanup.call();
  disconnect1_future.get();
  disconnect2_future.get();
  EXPECT_TRUE(disconnect1_finished.load());
  EXPECT_TRUE(disconnect2_finished.load());

  // All in-flight unconfigures are now finished. The driver safely transitions to kPeripheralReady.
  ExpectStateEventual(UsbPeripheral::DeviceState::kPeripheralReady);
}

TEST_F(UnmanagedUsbPeripheralReadyTest, HostReconnectSetConfigurationDeferredDuringDisconnect) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients_res = TransitionToPeripheralReady();
  ASSERT_OK(function_clients_res);
  auto fake_function = function_clients_res.value().fakes[0];
  ASSERT_NE(nullptr, fake_function);

  // Connect host to transition to kHostConnected.
  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  // Configure first to set up active configuration 1.
  fdescriptor::wire::UsbSetup set_config = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 0,
  };
  auto set_res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(set_res.ok()) << set_res.FormatDescription();
  ASSERT_TRUE(set_res->is_ok());

  // Intercept SetConfigured(false) to hold disconnect unconfiguration in-flight.
  std::mutex completer_lock;
  std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> deferred_unconfigure;
  auto callback_cleanup =
      fit::defer([&]() { fake_function->set_on_set_configured_async(nullptr); });
  fake_function->set_on_set_configured_async(
      [&](bool configured, FakeUsbFunction::SetConfiguredCompleterAsync completer) {
        if (!configured) {
          std::lock_guard lock(completer_lock);
          deferred_unconfigure.emplace(std::move(completer));
        } else {
          completer.ReplySuccess();
        }
      });

  // Host disconnects -> begins asynchronous unconfiguration. Run on a background thread because
  // SetConnected(false) blocks until the held SetConfigured(false) completer is resolved.
  std::atomic<bool> disconnect_finished = false;
  auto disconnect_future = std::async(std::launch::async, [&]() {
    ASSERT_OK(dci()->SetConnected(false).status());
    disconnect_finished.store(true);
  });
  dut().runtime().RunUntil([&]() {
    std::lock_guard lock(completer_lock);
    return deferred_unconfigure.has_value();
  });
  WaitForDisconnectEventCount(1);
  EXPECT_FALSE(disconnect_finished.load());

  // Host rapidly reconnects.
  ASSERT_OK(dci()->SetConnected(true).status());

  // Host issues SET_CONFIGURATION(1) asynchronously via Control request.
  // Because disconnect unconfigure is in-flight, this should be deferred until unconfigure
  // completes. Run on a background thread because Control() blocks while deferred.
  std::atomic<bool> configure_finished = false;
  auto configure_future = std::async(std::launch::async, [&]() {
    auto res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    EXPECT_TRUE(res->is_ok());
    configure_finished.store(true);
  });
  // completer_cleanup is declared after configure_future so that upon test failure or exception,
  // its destructor runs before ~future() blocks waiting on Control().
  auto completer_cleanup = fit::defer([&]() {
    std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> completer_to_run;
    {
      std::lock_guard lock(completer_lock);
      completer_to_run = std::move(deferred_unconfigure);
      deferred_unconfigure.reset();
    }
    if (completer_to_run.has_value()) {
      completer_to_run->ReplySuccess();
    }
  });

  // Wait until the driver receives and registers the deferred SET_CONFIGURATION.
  dut().runtime().RunUntil([&]() {
    bool pending = false;
    dut().RunInDriverContext(
        [&](UsbPeripheral& peripheral) { pending = peripheral.HasPendingSetConfiguration(); });
    return pending;
  });

  // While deferred_unconfigure is outstanding, SET_CONFIGURATION must NOT complete yet.
  EXPECT_FALSE(configure_finished.load());

  // Resolve the disconnect unconfigure completer.
  completer_cleanup.call();
  disconnect_future.get();
  EXPECT_TRUE(disconnect_finished.load());

  // Now the deferred SET_CONFIGURATION completes and configures the functions cleanly.
  configure_future.get();
  EXPECT_TRUE(configure_finished.load());

  // Verify configuration is 1.
  fdescriptor::wire::UsbSetup get_config = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestIn,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetConfiguration),
      .w_value = 0,
      .w_index = 0,
      .w_length = 1,
  };
  auto get_res = dci()->Control(get_config, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(get_res.ok()) << get_res.FormatDescription();
  ASSERT_TRUE(get_res->is_ok());
  ASSERT_EQ(get_res->value()->read.size(), 1u);
  EXPECT_EQ(get_res->value()->read[0], 1);
}

TEST_F(UnmanagedUsbPeripheralReadyTest,
       HostDisconnectWhileSetConfigurationDeferredCancelsCompleter) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients_res = TransitionToPeripheralReady();
  ASSERT_OK(function_clients_res);
  auto fake_function = function_clients_res.value().fakes[0];
  ASSERT_NE(nullptr, fake_function);

  // Connect host to transition to kHostConnected.
  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  // Configure first to set up active configuration 1.
  fdescriptor::wire::UsbSetup set_config = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 0,
  };
  auto set_res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(set_res.ok()) << set_res.FormatDescription();
  ASSERT_TRUE(set_res->is_ok());

  // Intercept SetConfigured(false) to hold disconnect unconfiguration in-flight.
  std::mutex completers_lock;
  std::vector<FakeUsbFunction::SetConfiguredCompleterAsync> deferred_unconfigures;
  auto callback_cleanup =
      fit::defer([&]() { fake_function->set_on_set_configured_async(nullptr); });
  fake_function->set_on_set_configured_async(
      [&](bool configured, FakeUsbFunction::SetConfiguredCompleterAsync completer) {
        if (!configured) {
          std::lock_guard lock(completers_lock);
          deferred_unconfigures.push_back(std::move(completer));
        } else {
          completer.ReplySuccess();
        }
      });

  // Host disconnects -> begins asynchronous unconfiguration. Run on a background thread because
  // SetConnected(false) blocks until the held SetConfigured(false) completer is resolved.
  std::atomic<bool> disconnect1_finished = false;
  auto disconnect1_future = std::async(std::launch::async, [&]() {
    ASSERT_OK(dci()->SetConnected(false).status());
    disconnect1_finished.store(true);
  });
  dut().runtime().RunUntil([&]() {
    std::lock_guard lock(completers_lock);
    return !deferred_unconfigures.empty();
  });
  WaitForDisconnectEventCount(1);
  EXPECT_FALSE(disconnect1_finished.load());

  // Host rapidly reconnects.
  ASSERT_OK(dci()->SetConnected(true).status());

  // Host issues SET_CONFIGURATION(1) asynchronously via Control request.
  // Because disconnect unconfigure is in-flight, this will be deferred into
  // pending_set_configuration_. Run on a background thread because Control() blocks while deferred.
  std::atomic<bool> configure_finished = false;
  zx_status_t configure_error = ZX_OK;
  auto configure_future = std::async(std::launch::async, [&]() {
    auto res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    if (res.ok() && res->is_error()) {
      configure_error = res->error_value();
    }
    configure_finished.store(true);
  });
  std::optional<std::future<void>> disconnect2_future;
  auto completer_cleanup = fit::defer([&]() {
    std::vector<FakeUsbFunction::SetConfiguredCompleterAsync> completers_to_run;
    {
      std::lock_guard lock(completers_lock);
      completers_to_run = std::move(deferred_unconfigures);
      deferred_unconfigures.clear();
    }
    for (auto& comp : completers_to_run) {
      comp.ReplySuccess();
    }
  });

  // Wait until the driver receives and registers the deferred SET_CONFIGURATION.
  dut().runtime().RunUntil([&]() {
    bool pending = false;
    dut().RunInDriverContext(
        [&](UsbPeripheral& peripheral) { pending = peripheral.HasPendingSetConfiguration(); });
    return pending;
  });

  EXPECT_FALSE(configure_finished.load());

  // Host disconnects again before the first unconfigure finishes. Run on a background thread
  // because SetConnected(false) blocks until the coalesced unconfigure batch completes.
  disconnect2_future =
      std::async(std::launch::async, [&]() { ASSERT_OK(dci()->SetConnected(false).status()); });
  WaitForDisconnectEventCount(2);

  // The deferred SET_CONFIGURATION must be canceled with ZX_ERR_CANCELED without hanging.
  configure_future.get();
  EXPECT_TRUE(configure_finished.load());
  EXPECT_EQ(configure_error, ZX_ERR_CANCELED);

  // Complete all in-flight unconfigures.
  completer_cleanup.call();
  disconnect1_future.get();
  disconnect2_future->get();
  ExpectStateEventual(UsbPeripheral::DeviceState::kPeripheralReady);
}

TEST_F(UnmanagedUsbPeripheralReadyTest,
       RapidClearFunctionsWhileTeardownInFlightDoesNotCompleteEarly) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients_res = TransitionToPeripheralReady();
  ASSERT_OK(function_clients_res);
  auto fake_function = function_clients_res.value().fakes[0];
  ASSERT_NE(nullptr, fake_function);

  std::mutex completer_lock;
  std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> deferred_completer;
  auto callback_cleanup =
      fit::defer([&]() { fake_function->set_on_set_configured_async(nullptr); });
  fake_function->set_on_set_configured_async(
      [&](bool configured, FakeUsbFunction::SetConfiguredCompleterAsync completer) {
        if (!configured) {
          std::lock_guard lock(completer_lock);
          deferred_completer.emplace(std::move(completer));
        } else {
          completer.ReplySuccess();
        }
      });

  auto peripheral_client = ConnectPeripheral();
  ASSERT_OK(peripheral_client);

  std::atomic<bool> first_clear_finished = false;
  auto first_clear_promise = std::async(std::launch::async, [&]() {
    auto res = peripheral_client.value()->ClearFunctions();
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    first_clear_finished.store(true);
  });

  dut().runtime().RunUntilIdle();
  dut().runtime().RunUntil([&]() {
    std::lock_guard lock(completer_lock);
    return deferred_completer.has_value();
  });

  // Second ClearFunctions arrives while first teardown is awaiting SetConfigured(false).
  std::atomic<bool> second_clear_finished = false;
  auto second_clear_promise = std::async(std::launch::async, [&]() {
    auto res = peripheral_client.value()->ClearFunctions();
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    second_clear_finished.store(true);
  });
  // completer_cleanup is declared after both clear promises so that upon test failure or exception,
  // its destructor runs before ~future() blocks waiting on ClearFunctions().
  auto completer_cleanup = fit::defer([&]() {
    std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> completer_to_run;
    {
      std::lock_guard lock(completer_lock);
      completer_to_run = std::move(deferred_completer);
      deferred_completer.reset();
    }
    if (completer_to_run.has_value()) {
      completer_to_run->ReplySuccess();
    }
  });

  dut().runtime().RunUntilIdle();
  // Neither ClearFunctions should have completed while teardown promises are in flight.
  EXPECT_FALSE(first_clear_finished.load());
  EXPECT_FALSE(second_clear_finished.load());
  ExpectState(UsbPeripheral::DeviceState::kClearingFunctions);

  // Now resolve the unconfigure completer.
  completer_cleanup.call();
  dut().runtime().RunUntilIdle();

  first_clear_promise.get();
  second_clear_promise.get();
  EXPECT_TRUE(first_clear_finished.load());
  EXPECT_TRUE(second_clear_finished.load());
  ExpectStateEventual(UsbPeripheral::DeviceState::kNoConfiguration);
}

// Verifies that when ClearFunctions() and a second SetConnected(false) arrive while a host
// disconnect's SetConfigured(false) batch is already in flight, they coalesce into the single
// active unconfigure batch and hold all completers until SetConfigured(false) finishes before
// stopping the controller.
TEST_F(UnmanagedUsbPeripheralReadyTest,
       ClearFunctionsWhileDisconnectUnconfigureInFlightWaitsForCompletion) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients_res = TransitionToPeripheralReady();
  ASSERT_OK(function_clients_res);
  auto fake_function = function_clients_res.value().fakes[0];
  ASSERT_NE(fake_function, nullptr);

  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  fuchsia_hardware_usb_descriptor::wire::UsbSetup set_config = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 0,
  };
  auto set_res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(set_res.ok()) << set_res.FormatDescription();
  ASSERT_TRUE(set_res->is_ok());

  std::mutex completers_lock;
  std::vector<FakeUsbFunction::SetConfiguredCompleterAsync> deferred_unconfigures;
  auto callback_cleanup =
      fit::defer([&]() { fake_function->set_on_set_configured_async(nullptr); });
  fake_function->set_on_set_configured_async(
      [&](bool configured, FakeUsbFunction::SetConfiguredCompleterAsync completer) {
        if (!configured) {
          std::lock_guard lock(completers_lock);
          deferred_unconfigures.push_back(std::move(completer));
        } else {
          completer.ReplySuccess();
        }
      });

  auto peripheral_client = ConnectPeripheral();
  ASSERT_OK(peripheral_client);

  // Host disconnects -> begins asynchronous SetConfigured(false). Run on a background thread
  // because SetConnected(false) is a synchronous FIDL call that blocks until the held
  // SetConfigured(false) completer is resolved by the main test thread.
  std::atomic<bool> disconnect_finished = false;
  auto disconnect_future = std::async(std::launch::async, [&] {
    EXPECT_OK(dci()->SetConnected(false).status());
    disconnect_finished.store(true);
  });
  dut().runtime().RunUntil([&]() {
    std::lock_guard lock(completers_lock);
    return !deferred_unconfigures.empty();
  });
  WaitForDisconnectEventCount(1);
  EXPECT_FALSE(disconnect_finished.load());

  // Call ClearFunctions while disconnect's SetConfigured(false) is still in flight. Run on a
  // background thread because ClearFunctions() is a synchronous FIDL call that blocks until the
  // held SetConfigured(false) completer is resolved by the main test thread.
  std::atomic<bool> clear_finished = false;
  auto clear_promise = std::async(std::launch::async, [&]() {
    auto res = peripheral_client.value()->ClearFunctions();
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    clear_finished.store(true);
  });
  dut().runtime().RunUntil([&] {
    bool clearing = false;
    dut().RunInDriverContext([&](UsbPeripheral& driver) {
      clearing = driver.SnapshotState() != UsbPeripheral::DeviceState::kHostConnected;
    });
    return clearing;
  });

  // Issue a second SetConnected(false) while ClearFunctions has transitioned out of kHostConnected
  // and unconfiguring_functions_ is true. Run on a background thread because SetConnected(false)
  // blocks until the coalesced unconfigure batch completes.
  std::atomic<bool> second_disconnect_finished = false;
  auto second_disconnect_future = std::async(std::launch::async, [&] {
    EXPECT_OK(dci()->SetConnected(false).status());
    second_disconnect_finished.store(true);
  });
  auto completer_cleanup = fit::defer([&]() {
    std::vector<FakeUsbFunction::SetConfiguredCompleterAsync> completers_to_run;
    {
      std::lock_guard lock(completers_lock);
      completers_to_run = std::move(deferred_unconfigures);
      deferred_unconfigures.clear();
    }
    for (auto& comp : completers_to_run) {
      comp.ReplySuccess();
    }
  });

  WaitForDisconnectEventCount(2);

  // ClearFunctions and both SetConnected(false) calls must wait for the in-flight
  // SetConfigured(false) to complete before stopping the controller or finishing teardown, and only
  // one SetConfigured(false) FIDL call should be issued.
  EXPECT_FALSE(disconnect_finished.load());
  EXPECT_FALSE(second_disconnect_finished.load());
  EXPECT_FALSE(clear_finished.load());
  ExpectControllerStarted(true);
  {
    std::lock_guard lock(completers_lock);
    EXPECT_EQ(deferred_unconfigures.size(), 1u);
  }

  completer_cleanup.call();

  disconnect_future.get();
  second_disconnect_future.get();
  EXPECT_TRUE(disconnect_finished.load());
  EXPECT_TRUE(second_disconnect_finished.load());
  clear_promise.get();
  EXPECT_TRUE(clear_finished.load());
  ExpectControllerStarted(false);
  ExpectStateEventual(UsbPeripheral::DeviceState::kNoConfiguration);
}

// Verifies that duplicate SetConnected(false) notifications arriving while an unconfigure batch is
// in flight coalesce into a single SetConfigured(false) call and hold both SetConnected(false)
// completers until unconfiguration finishes, while subsequent SetConnected(false) calls in
// kPeripheralReady are no-ops.
TEST_F(UnmanagedUsbPeripheralReadyTest,
       DuplicateSetConnectedFalseCoalescesUnconfigureAndHoldsBothCompleters) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients_res = TransitionToPeripheralReady();
  ASSERT_OK(function_clients_res);
  auto fake_function = function_clients_res.value().fakes[0];
  ASSERT_NE(nullptr, fake_function);

  std::mutex completer_lock;
  std::atomic<uint32_t> unconfigure_calls{0};
  std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> deferred_unconfigure;
  auto callback_cleanup =
      fit::defer([&]() { fake_function->set_on_set_configured_async(nullptr); });
  fake_function->set_on_set_configured_async(
      [&](bool configured, FakeUsbFunction::SetConfiguredCompleterAsync completer) {
        if (!configured) {
          uint32_t call_idx = unconfigure_calls.fetch_add(1);
          if (call_idx == 0) {
            std::lock_guard lock(completer_lock);
            deferred_unconfigure.emplace(std::move(completer));
          } else {
            completer.ReplySuccess();
          }
        } else {
          completer.ReplySuccess();
        }
      });

  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  fuchsia_hardware_usb_descriptor::wire::UsbSetup set_config = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 0,
  };
  auto set_res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(set_res.ok()) << set_res.FormatDescription();
  ASSERT_TRUE(set_res->is_ok());

  // Call #1: e.g. Dwc3::HandleResetEvent() or Dwc3::HandleDisconnectedEvent() calling
  // SetConnected(false) while the function unconfigure is asynchronous. Run on a background thread
  // because SetConnected(false) is a synchronous FIDL call that blocks until the held
  // SetConfigured(false) completer is resolved by the main test thread.
  std::atomic<bool> set_connected_1_finished = false;
  auto set_connected_1_future = std::async(std::launch::async, [&] {
    EXPECT_OK(dci()->SetConnected(false).status());
    set_connected_1_finished.store(true);
  });

  dut().runtime().RunUntil([&]() {
    std::lock_guard lock(completer_lock);
    return deferred_unconfigure.has_value();
  });
  WaitForDisconnectEventCount(1);

  // Call #2: e.g. Dwc3::OnConnectStatusChanged(false) calling SetConnected(false) while Call #1's
  // SetConfigured(false) is still in flight. Run on a background thread because SetConnected(false)
  // blocks until the coalesced unconfigure batch completes.
  std::atomic<bool> set_connected_2_finished = false;
  auto set_connected_2_future = std::async(std::launch::async, [&] {
    EXPECT_OK(dci()->SetConnected(false).status());
    set_connected_2_finished.store(true);
  });
  auto completer_cleanup = fit::defer([&] {
    std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> completer_to_run;
    {
      std::lock_guard lock(completer_lock);
      completer_to_run = std::move(deferred_unconfigure);
      deferred_unconfigure.reset();
    }
    if (completer_to_run.has_value()) {
      completer_to_run->ReplySuccess();
    }
  });
  WaitForDisconnectEventCount(2);

  // The second SetConnected(false) must coalesce onto the single in-flight unconfigure batch
  // rather than spawning a second batch, and BOTH SetConnected(false) calls must remain pending
  // until the function finishes unconfiguring so Dwc3's connection wake lease is held across the
  // entire teardown.
  EXPECT_EQ(unconfigure_calls.load(), 1u);
  EXPECT_FALSE(set_connected_1_finished.load());
  EXPECT_FALSE(set_connected_2_finished.load());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  completer_cleanup.call();

  set_connected_1_future.get();
  set_connected_2_future.get();
  EXPECT_TRUE(set_connected_1_finished.load());
  EXPECT_TRUE(set_connected_2_finished.load());
  ExpectStateEventual(UsbPeripheral::DeviceState::kPeripheralReady);

  // A subsequent SetConnected(false) when already in kPeripheralReady must be a no-op.
  ASSERT_OK(dci()->SetConnected(false).status());
  WaitForDisconnectEventCount(3);
  EXPECT_EQ(unconfigure_calls.load(), 1u);
}

// Verifies that when a function calls Deconfigure() while connected, the peripheral transitions to
// kUnregisteringFunction and unconfigures remaining functions before stopping the controller, and a
// concurrent SetConnected(false) coalesces into that unconfigure batch and waits for completion.
TEST_F(UnmanagedUsbPeripheralReadyTest,
       SetConnectedFalseWhileFunctionUnregisteredInFlightWaitsForCompletion) {
  usb_peripheral_config::Config config;
  config.functions() = {"test", "cdc"};
  StartDriverWithConfig(config);

  auto function_clients_res = TransitionToPeripheralReady(2);
  ASSERT_OK(function_clients_res);
  auto remaining_fake = function_clients_res.value().fakes[1];
  ASSERT_NE(nullptr, remaining_fake);

  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  fuchsia_hardware_usb_descriptor::wire::UsbSetup set_config = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 0,
  };
  auto set_res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(set_res.ok()) << set_res.FormatDescription();
  ASSERT_TRUE(set_res->is_ok());

  std::mutex completer_lock;
  std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> deferred_unconfigure;
  auto callback_cleanup =
      fit::defer([&]() { remaining_fake->set_on_set_configured_async(nullptr); });
  remaining_fake->set_on_set_configured_async(
      [&](bool configured, FakeUsbFunction::SetConfiguredCompleterAsync completer) {
        if (!configured) {
          std::lock_guard lock(completer_lock);
          deferred_unconfigure.emplace(std::move(completer));
        } else {
          completer.ReplySuccess();
        }
      });

  // Function 0 calls Deconfigure(), which triggers FunctionUnregistered() ->
  // state_ = kUnregisteringFunction and asynchronously calls SetConfigured(false) on remaining
  // Function 1. Run on a background thread because Deconfigure() is a synchronous FIDL call that
  // blocks until the held SetConfigured(false) completer is resolved by the main test thread.
  std::atomic<bool> deconfigure_finished = false;
  auto deconfigure_future = std::async(std::launch::async, [&]() {
    auto res = function_clients_res.value().clients[0]->Deconfigure();
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    if (res.ok()) {
      EXPECT_TRUE(res->is_ok());
    }
    deconfigure_finished.store(true);
  });

  dut().runtime().RunUntil([&]() {
    std::lock_guard lock(completer_lock);
    return deferred_unconfigure.has_value() || deconfigure_finished.load();
  });
  {
    std::lock_guard lock(completer_lock);
    EXPECT_TRUE(deferred_unconfigure.has_value());
  }
  ExpectState(UsbPeripheral::DeviceState::kUnregisteringFunction);
  EXPECT_FALSE(deconfigure_finished.load());

  // While FunctionUnregistered is in flight (state_ == kUnregisteringFunction,
  // clear_in_progress_ == false), SetConnected(false) arrives. It must wait for
  // FunctionUnregistered to complete SetConfigured and StopController rather than replying early.
  // Run on a background thread because SetConnected(false) blocks until the in-flight unconfigure
  // batch completes.
  std::atomic<bool> disconnect_finished = false;
  auto disconnect_future = std::async(std::launch::async, [&] {
    EXPECT_OK(dci()->SetConnected(false).status());
    disconnect_finished.store(true);
  });
  auto completer_cleanup = fit::defer([&]() {
    std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> completer_to_run;
    {
      std::lock_guard lock(completer_lock);
      completer_to_run = std::move(deferred_unconfigure);
      deferred_unconfigure.reset();
    }
    if (completer_to_run.has_value()) {
      completer_to_run->ReplySuccess();
    }
  });

  WaitForDisconnectEventCount(1);
  EXPECT_FALSE(disconnect_finished.load());
  EXPECT_FALSE(deconfigure_finished.load());
  ExpectControllerStarted(true);

  completer_cleanup.call();

  deconfigure_future.get();
  disconnect_future.get();
  EXPECT_TRUE(deconfigure_finished.load());
  EXPECT_TRUE(disconnect_finished.load());
  ExpectControllerStarted(false);
  ExpectStateEventual(UsbPeripheral::DeviceState::kWaitForFunctionBind);
}

// Verifies that if a host disconnect (SetConnected(false)) arrives during the SetConfigured(false)
// phase of a repeated SET_CONFIGURATION(1) reconfiguration, the pending reconfigure step is
// canceled with ZX_ERR_CANCELED without sending a second SetConfigured(false) or a stale
// SetConfigured(true).
TEST_F(UnmanagedUsbPeripheralReadyTest,
       DisconnectDuringReconfigurationCancelsPendingConfigureAndLeavesUnconfigured) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients_res = TransitionToPeripheralReady();
  ASSERT_OK(function_clients_res);
  auto fake_function = function_clients_res.value().fakes[0];
  ASSERT_NE(nullptr, fake_function);

  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  fuchsia_hardware_usb_descriptor::wire::UsbSetup set_config = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 0,
  };
  auto set_res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(set_res.ok()) << set_res.FormatDescription();
  ASSERT_TRUE(set_res->is_ok());

  std::mutex completer_lock;
  std::vector<FakeUsbFunction::SetConfiguredCompleterAsync> deferred_unconfigures;
  std::atomic<uint32_t> subsequent_configure_true_calls{0};
  std::atomic<uint32_t> unconfigure_calls{0};
  auto callback_cleanup =
      fit::defer([&]() { fake_function->set_on_set_configured_async(nullptr); });
  fake_function->set_on_set_configured_async(
      [&](bool configured, FakeUsbFunction::SetConfiguredCompleterAsync completer) {
        if (!configured) {
          unconfigure_calls.fetch_add(1);
          std::lock_guard lock(completer_lock);
          deferred_unconfigures.push_back(std::move(completer));
        } else {
          subsequent_configure_true_calls.fetch_add(1);
          completer.ReplySuccess();
        }
      });

  // Issue a second SET_CONFIGURATION(1) while already configured. Per USB 2.0 section 9.1.1.5,
  // UsbFunction::Configure() initiates unconfiguration (StartUnconfigure) and queues
  // pending_configure_ (true) to run after the unconfigure finishes. Run on a background thread
  // because Control() is a synchronous FIDL call that blocks until the held SetConfigured(false)
  // completer is resolved by the main test thread.
  std::atomic<bool> second_set_config_finished = false;
  auto second_set_config_future = std::async(std::launch::async, [&]() {
    auto res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    if (res.ok()) {
      EXPECT_TRUE(res->is_error());
      if (res->is_error()) {
        EXPECT_EQ(res->error_value(), ZX_ERR_CANCELED);
      }
    }
    second_set_config_finished.store(true);
  });

  dut().runtime().RunUntil([&]() {
    std::lock_guard lock(completer_lock);
    return !deferred_unconfigures.empty();
  });
  EXPECT_FALSE(second_set_config_finished.load());

  // While the reconfiguration's SetConfigured(false) is in flight and pending_configure_ (true) is
  // queued, host disconnects (calling SetConfigured(false) on the function). This must cancel the
  // queued pending_configure_ (true) and wait for the in-flight unconfigure without sending a stale
  // SetConfigured(true) to the function driver. Run on a background thread because
  // SetConnected(false) blocks until the in-flight unconfigure completes.
  std::atomic<bool> disconnect_finished = false;
  auto disconnect_future = std::async(std::launch::async, [&] {
    EXPECT_OK(dci()->SetConnected(false).status());
    disconnect_finished.store(true);
  });
  auto completer_cleanup = fit::defer([&] {
    std::vector<FakeUsbFunction::SetConfiguredCompleterAsync> completers_to_run;
    {
      std::lock_guard lock(completer_lock);
      completers_to_run = std::move(deferred_unconfigures);
      deferred_unconfigures.clear();
    }
    for (auto& completer : completers_to_run) {
      completer.ReplySuccess();
    }
  });

  WaitForDisconnectEventCount(1);
  dut().runtime().RunUntil(
      [&] { return second_set_config_finished.load() || unconfigure_calls.load() > 1u; });
  EXPECT_TRUE(second_set_config_finished.load());
  EXPECT_FALSE(disconnect_finished.load());

  completer_cleanup.call();

  second_set_config_future.get();
  disconnect_future.get();
  EXPECT_TRUE(disconnect_finished.load());
  EXPECT_EQ(subsequent_configure_true_calls.load(), 0u);
  EXPECT_EQ(unconfigure_calls.load(), 1u);
  ExpectStateEventual(UsbPeripheral::DeviceState::kPeripheralReady);
}

// Verifies that if a host disconnect (SetConnected(false)) arrives while the initial
// SetConfigured(true) from SET_CONFIGURATION(1) is still in flight, SET_CONFIGURATION(1) is
// canceled with ZX_ERR_CANCELED, SetConfigured(false) is queued on the FIFO channel, and a late
// ZX_OK reply to SetConfigured(true) does not leave the peripheral configured.
TEST_F(UnmanagedUsbPeripheralReadyTest,
       DisconnectWhileInitialSetConfigurationInFlightCancelsAndLeavesUnconfigured) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients_res = TransitionToPeripheralReady();
  ASSERT_OK(function_clients_res);
  auto fake_function = function_clients_res.value().fakes[0];
  ASSERT_NE(nullptr, fake_function);

  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  std::mutex completer_lock;
  std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> deferred_configure;
  std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> deferred_unconfigure;
  auto callback_cleanup =
      fit::defer([&]() { fake_function->set_on_set_configured_async(nullptr); });
  fake_function->set_on_set_configured_async(
      [&](bool configured, FakeUsbFunction::SetConfiguredCompleterAsync completer) {
        std::lock_guard lock(completer_lock);
        if (configured) {
          deferred_configure.emplace(std::move(completer));
        } else {
          deferred_unconfigure.emplace(std::move(completer));
        }
      });

  fuchsia_hardware_usb_descriptor::wire::UsbSetup set_config = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 0,
  };

  // Start initial SET_CONFIGURATION(1), which puts UsbFunction into kConfiguring. Run on a
  // background thread because Control() is a synchronous FIDL call that blocks until the held
  // SetConfigured(true) completer is resolved by the main test thread.
  std::atomic<bool> set_config_finished = false;
  auto set_config_future = std::async(std::launch::async, [&]() {
    auto res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    if (res.ok()) {
      EXPECT_TRUE(res->is_error());
      if (res->is_error()) {
        EXPECT_EQ(res->error_value(), ZX_ERR_CANCELED);
      }
    }
    set_config_finished.store(true);
  });

  dut().runtime().RunUntil([&]() {
    std::lock_guard lock(completer_lock);
    return deferred_configure.has_value();
  });

  // Host disconnects while SetConfigured(true) is still in flight. Run on a background thread
  // because SetConnected(false) blocks until the held SetConfigured(false) completer is resolved
  // by the main test thread.
  std::atomic<bool> disconnect_finished = false;
  auto disconnect_future = std::async(std::launch::async, [&] {
    EXPECT_OK(dci()->SetConnected(false).status());
    disconnect_finished.store(true);
  });
  auto completer_cleanup = fit::defer([&]() {
    std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> config_to_run;
    std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> unconfig_to_run;
    {
      std::lock_guard lock(completer_lock);
      config_to_run = std::move(deferred_configure);
      deferred_configure.reset();
      unconfig_to_run = std::move(deferred_unconfigure);
      deferred_unconfigure.reset();
    }
    if (config_to_run.has_value()) {
      config_to_run->ReplySuccess();
    }
    if (unconfig_to_run.has_value()) {
      unconfig_to_run->ReplySuccess();
    }
  });

  WaitForDisconnectEventCount(1);
  dut().runtime().RunUntil([&]() {
    std::lock_guard lock(completer_lock);
    return deferred_unconfigure.has_value();
  });
  {
    std::lock_guard lock(completer_lock);
    EXPECT_TRUE(deferred_unconfigure.has_value());
  }

  // Because the FIDL channel is FIFO, the function driver replies OK to SetConfigured(true) first
  // before replying to SetConfigured(false). Because kConfiguring was superseded by kUnconfiguring,
  // SET_CONFIGURATION(1) must fail with ZX_ERR_CANCELED and must not commit configuration_ = 1.
  {
    std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> config_to_run;
    {
      std::lock_guard lock(completer_lock);
      config_to_run = std::move(deferred_configure);
      deferred_configure.reset();
    }
    ASSERT_TRUE(config_to_run.has_value());
    config_to_run->ReplySuccess();
  }

  set_config_future.get();
  EXPECT_TRUE(set_config_finished.load());
  EXPECT_FALSE(disconnect_finished.load());

  completer_cleanup.call();
  disconnect_future.get();
  EXPECT_TRUE(disconnect_finished.load());
  ExpectStateEventual(UsbPeripheral::DeviceState::kPeripheralReady);

  fuchsia_hardware_usb_descriptor::wire::UsbSetup get_config = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestIn,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetConfiguration),
      .w_value = 0,
      .w_index = 0,
      .w_length = 1,
  };
  auto get_res = dci()->Control(get_config, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(get_res.ok()) << get_res.FormatDescription();
  ASSERT_TRUE(get_res->is_ok());
  ASSERT_EQ(get_res->value()->read.size(), 1u);
  EXPECT_EQ(get_res->value()->read[0], 0);
}

// Verifies that when Deconfigure() triggers FunctionUnregistered(), all functions finish
// unconfiguring before dci_->StopController() is called, and a DCI driver (such as dwc2) that
// synchronously calls UsbDciInterface::SetConnected(false) from inside StopController() receives an
// immediate reply without deadlocking on executor_.
TEST_F(UnmanagedUsbPeripheralReadyTest,
       StopControllerCallingSetConnectedFalseSynchronouslyDoesNotDeadlockOnDeconfigure) {
  usb_peripheral_config::Config config;
  config.functions() = {"test", "cdc"};
  StartDriverWithConfig(config);

  auto function_clients_res = TransitionToPeripheralReady(2);
  ASSERT_OK(function_clients_res);

  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  fuchsia_hardware_usb_descriptor::wire::UsbSetup set_config = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 0,
  };
  auto set_res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(set_res.ok()) << set_res.FormatDescription();
  ASSERT_TRUE(set_res->is_ok());

  // Simulate Dwc2::StopController() synchronously calling UsbDciInterface::SetConnected(false)
  // while UsbPeripheral's async dci_->StopController() call is in flight on the single dispatcher.
  std::atomic<uint32_t> stop_set_connected_calls{0};
  auto on_stop_cleanup = fit::defer([&] {
    dut().RunInEnvironmentTypeContext(
        [](UsbPeripheralTestEnvironment& env) { env.dci().set_on_stop_controller(nullptr); });
  });
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().set_on_stop_controller([&] {
      EXPECT_FALSE(function_clients_res.value().fakes[1]->configured());
      EXPECT_OK(dci()->SetConnected(false).status());
      stop_set_connected_calls.fetch_add(1);
    });
  });

  auto deconfigure_res = function_clients_res.value().clients[0]->Deconfigure();
  ASSERT_TRUE(deconfigure_res.ok()) << deconfigure_res.FormatDescription();
  EXPECT_TRUE(deconfigure_res->is_ok());

  EXPECT_EQ(stop_set_connected_calls.load(), 1u);
  ExpectControllerStarted(false);
  ExpectStateEventual(UsbPeripheral::DeviceState::kWaitForFunctionBind);
}

// Verifies that when ClearFunctions() tears down the peripheral, any concurrent SetConnected(false)
// arriving while unconfiguration is in flight coalesces and completes before dci_->StopController()
// is called, and a DCI driver (such as dwc2) that synchronously calls
// UsbDciInterface::SetConnected(false) from inside StopController() receives an immediate reply
// without deadlocking on executor_.
TEST_F(UnmanagedUsbPeripheralReadyTest,
       StopControllerCallingSetConnectedFalseSynchronouslyDoesNotDeadlockOnClearFunctions) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients_res = TransitionToPeripheralReady();
  ASSERT_OK(function_clients_res);
  auto fake_function = function_clients_res.value().fakes[0];
  ASSERT_NE(nullptr, fake_function);

  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  fuchsia_hardware_usb_descriptor::wire::UsbSetup set_config = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 0,
  };
  auto set_res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(set_res.ok()) << set_res.FormatDescription();
  ASSERT_TRUE(set_res->is_ok());

  std::mutex completer_lock;
  std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> deferred_unconfigure;
  auto callback_cleanup = fit::defer([&] { fake_function->set_on_set_configured_async(nullptr); });
  fake_function->set_on_set_configured_async(
      [&](bool configured, FakeUsbFunction::SetConfiguredCompleterAsync completer) {
        if (!configured) {
          std::lock_guard lock(completer_lock);
          deferred_unconfigure.emplace(std::move(completer));
        } else {
          completer.ReplySuccess();
        }
      });

  std::atomic<bool> first_disconnect_finished{false};
  // Simulate Dwc2::StopController() synchronously calling UsbDciInterface::SetConnected(false)
  // while UsbPeripheral's async dci_->StopController() call is in flight on the single dispatcher.
  std::atomic<uint32_t> stop_set_connected_calls{0};
  auto on_stop_cleanup = fit::defer([&] {
    dut().RunInEnvironmentTypeContext(
        [](UsbPeripheralTestEnvironment& env) { env.dci().set_on_stop_controller(nullptr); });
  });
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().set_on_stop_controller([&] {
      EXPECT_OK(dci()->SetConnected(false).status());
      stop_set_connected_calls.fetch_add(1);
    });
  });

  auto peripheral_client = ConnectPeripheral();
  ASSERT_OK(peripheral_client);
  std::atomic<bool> clear_finished{false};
  // ClearFunctions() is a synchronous FIDL call that blocks until SetConfigured(false) completes.
  // Run it on a background thread so the main test thread can issue a concurrent
  // SetConnected(false) during the in-flight teardown window and resolve deferred_unconfigure.
  auto clear_future = std::async(std::launch::async, [&] {
    auto clear_res = peripheral_client.value()->ClearFunctions();
    EXPECT_TRUE(clear_res.ok()) << clear_res.FormatDescription();
    clear_finished.store(true);
  });

  dut().runtime().RunUntil([&] {
    std::lock_guard lock(completer_lock);
    return deferred_unconfigure.has_value();
  });

  // A disconnect arriving while ClearFunctions's unconfigure batch is still in flight must coalesce
  // and wait rather than replying early while the function is still unconfiguring. Run on a
  // background thread because SetConnected(false) blocks until deferred_unconfigure is resolved.
  auto first_disconnect_future = std::async(std::launch::async, [&] {
    EXPECT_OK(dci()->SetConnected(false).status());
    first_disconnect_finished.store(true);
  });
  auto completer_cleanup = fit::defer([&] {
    std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> completer_to_run;
    {
      std::lock_guard lock(completer_lock);
      completer_to_run = std::move(deferred_unconfigure);
      deferred_unconfigure.reset();
    }
    if (completer_to_run.has_value()) {
      completer_to_run->ReplySuccess();
    }
  });

  WaitForDisconnectEventCount(1);
  EXPECT_FALSE(first_disconnect_finished.load());
  EXPECT_FALSE(clear_finished.load());

  completer_cleanup.call();

  first_disconnect_future.get();
  clear_future.get();
  EXPECT_TRUE(first_disconnect_finished.load());
  EXPECT_TRUE(clear_finished.load());
  EXPECT_EQ(stop_set_connected_calls.load(), 1u);
  ExpectControllerStarted(false);
  ExpectStateEventual(UsbPeripheral::DeviceState::kNoConfiguration);
}

// Verifies that overlapping SET_CONFIGURATION control requests arriving while an earlier
// SET_CONFIGURATION batch is still awaiting SetConfigured() replies are queued in
// pending_set_configuration_ (with newer queued requests superseding older ones with
// ZX_ERR_CANCELED) and executed sequentially once the active batch completes.
TEST_F(UnmanagedUsbPeripheralReadyTest, OverlappingSetConfigurationCallsAreSerialized) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients_res = TransitionToPeripheralReady();
  ASSERT_OK(function_clients_res);
  auto fake_function = function_clients_res.value().fakes[0];
  ASSERT_NE(nullptr, fake_function);

  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  std::mutex completer_lock;
  std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> deferred_first_configure;
  std::atomic<uint32_t> configure_true_calls{0};
  auto callback_cleanup = fit::defer([&] { fake_function->set_on_set_configured_async(nullptr); });
  fake_function->set_on_set_configured_async(
      [&](bool configured, FakeUsbFunction::SetConfiguredCompleterAsync completer) {
        if (configured) {
          uint32_t count = configure_true_calls.fetch_add(1) + 1;
          if (count == 1) {
            std::lock_guard lock(completer_lock);
            deferred_first_configure.emplace(std::move(completer));
            return;
          }
        }
        completer.ReplySuccess();
      });

  fuchsia_hardware_usb_descriptor::wire::UsbSetup set_config_1 = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 0,
  };
  fuchsia_hardware_usb_descriptor::wire::UsbSetup set_config_0 = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 0,
      .w_index = 0,
      .w_length = 0,
  };

  // Run the first SET_CONFIGURATION(1) on a background thread because Control() is a synchronous
  // FIDL call that blocks until the held SetConfigured(true) completer is resolved by the main
  // test thread.
  std::atomic<bool> first_finished = false;
  auto first_future = std::async(std::launch::async, [&] {
    auto res = dci()->Control(set_config_1, fidl::VectorView<uint8_t>());
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    if (res.ok()) {
      EXPECT_TRUE(res->is_ok());
    }
    first_finished.store(true);
  });

  dut().runtime().RunUntil([&] {
    std::lock_guard lock(completer_lock);
    return deferred_first_configure.has_value();
  });

  // Issue a second SET_CONFIGURATION(0) while the first SET_CONFIGURATION(1) is still in flight.
  // It should be queued in pending_set_configuration_. Run on a background thread because Control()
  // blocks while queued in pending_set_configuration_.
  std::atomic<bool> second_finished = false;
  auto second_future = std::async(std::launch::async, [&] {
    auto res = dci()->Control(set_config_0, fidl::VectorView<uint8_t>());
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    if (res.ok()) {
      EXPECT_TRUE(res->is_error());
      if (res->is_error()) {
        EXPECT_EQ(res->error_value(), ZX_ERR_CANCELED);
      }
    }
    second_finished.store(true);
  });

  dut().runtime().RunUntil([&] {
    bool has_pending = false;
    dut().RunInDriverContext(
        [&](UsbPeripheral& driver) { has_pending = driver.HasPendingSetConfiguration(); });
    return has_pending || second_finished.load();
  });
  EXPECT_FALSE(second_finished.load());

  // Issue a third SET_CONFIGURATION(1) which supersedes the queued SET_CONFIGURATION(0). Run on a
  // background thread because Control() blocks until the first SET_CONFIGURATION(1) completes.
  std::atomic<bool> third_finished = false;
  auto third_future = std::async(std::launch::async, [&] {
    auto res = dci()->Control(set_config_1, fidl::VectorView<uint8_t>());
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    if (res.ok()) {
      EXPECT_TRUE(res->is_ok());
    }
    third_finished.store(true);
  });
  auto completer_cleanup = fit::defer([&] {
    std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> completer_to_run;
    {
      std::lock_guard lock(completer_lock);
      completer_to_run = std::move(deferred_first_configure);
      deferred_first_configure.reset();
    }
    if (completer_to_run.has_value()) {
      completer_to_run->ReplySuccess();
    }
  });

  dut().runtime().RunUntil([&] { return second_finished.load(); });
  second_future.get();
  EXPECT_FALSE(first_finished.load());
  EXPECT_FALSE(third_finished.load());

  // Release the first SetConfigured(true). Both the first and third SET_CONFIGURATION(1) should now
  // complete sequentially.
  completer_cleanup.call();

  first_future.get();
  third_future.get();
  EXPECT_TRUE(first_finished.load());
  EXPECT_TRUE(third_finished.load());
  EXPECT_EQ(configure_true_calls.load(), 2u);
}

// Verifies that while UsbFunctionInterface::Control() is in flight, the function driver can make
// synchronous UsbFunction FIDL calls (e.g. DisableEndpoint) back into usb-peripheral and the DCI
// driver can concurrently invoke UsbDciInterface::SetSpeed() without deadlocking.
TEST_F(UnmanagedUsbPeripheralReadyTest,
       FunctionControlCallingUsbFunctionAndSetConnectedDoesNotDeadlock) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients_res = TransitionToPeripheralReady();
  ASSERT_OK(function_clients_res);
  auto fake_function = function_clients_res.value().fakes[0];
  ASSERT_NE(nullptr, fake_function);

  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  fuchsia_hardware_usb_descriptor::wire::UsbSetup set_config = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 0,
  };
  auto set_res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(set_res.ok()) << set_res.FormatDescription();
  ASSERT_TRUE(set_res->is_ok());

  auto control_cleanup = fit::defer([&] { fake_function->set_on_control(nullptr); });
  fake_function->set_on_control([&] {
    // While handling UsbFunctionInterface::Control, the DCI interface server dispatcher must not be
    // blocked synchronously, allowing incoming UsbDciInterface calls (like SetSpeed) and re-entrant
    // UsbFunction calls (like DisableEndpoint) to complete without deadlocking.
    EXPECT_OK(dci()->SetSpeed(fdescriptor::wire::UsbSpeed::kHigh).status());
    auto disable_res = function_clients_res.value().clients[0]->DisableEndpoint(0x01);
    EXPECT_TRUE(disable_res.ok()) << disable_res.FormatDescription();
    if (disable_res.ok()) {
      EXPECT_TRUE(disable_res->is_ok());
    }
  });

  fuchsia_hardware_usb_descriptor::wire::UsbSetup class_setup = {
      .bm_request_type = static_cast<uint8_t>(fdescriptor::EndpointDirection::kIn |
                                              fdescriptor::RequestRecipient::kInterface |
                                              fdescriptor::RequestType::kClass),
      .b_request = 0x01,
      .w_value = 0,
      .w_index = 0,
      .w_length = 3,
  };
  auto ctrl_res = dci()->Control(class_setup, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(ctrl_res.ok()) << ctrl_res.FormatDescription();
  ASSERT_TRUE(ctrl_res->is_ok());
  EXPECT_EQ(ctrl_res->value()->read.size(), 3u);
}

// Verifies that when two SET_CONFIGURATION(1) requests arrive while a reconfiguration unconfigure
// (kUnconfiguring) is in flight, the first pending_configure_ receives ZX_ERR_CANCELED and only a
// single SetConfigured(true) RPC is dispatched once the unconfigure completes.
TEST_F(UnmanagedUsbPeripheralReadyTest,
       TwoConfigureCallsWhileUnconfiguringCancelsFirstAndSendsSingleConfigure) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients_res = TransitionToPeripheralReady();
  ASSERT_OK(function_clients_res);
  auto fake_function = function_clients_res.value().fakes[0];
  ASSERT_NE(nullptr, fake_function);

  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  fuchsia_hardware_usb_descriptor::wire::UsbSetup set_config = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 0,
  };
  auto initial_res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(initial_res.ok()) << initial_res.FormatDescription();
  ASSERT_TRUE(initial_res->is_ok());

  std::mutex completer_lock;
  std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> deferred_unconfigure;
  std::atomic<uint32_t> configure_true_calls = 0;
  std::atomic<uint32_t> unconfigure_calls = 0;
  auto callback_cleanup = fit::defer([&] { fake_function->set_on_set_configured_async(nullptr); });
  fake_function->set_on_set_configured_async(
      [&](bool configured, FakeUsbFunction::SetConfiguredCompleterAsync completer) {
        if (!configured) {
          unconfigure_calls.fetch_add(1);
          std::lock_guard lock(completer_lock);
          deferred_unconfigure.emplace(std::move(completer));
        } else {
          configure_true_calls.fetch_add(1);
          completer.ReplySuccess();
        }
      });

  fuchsia_hardware_usb_descriptor::wire::UsbSetup set_config_0 = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 0,
      .w_index = 0,
      .w_length = 0,
  };
  std::atomic<bool> set_config_0_finished = false;
  auto set_config_0_future = std::async(std::launch::async, [&] {
    auto res = dci()->Control(set_config_0, fidl::VectorView<uint8_t>());
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    if (res.ok()) {
      EXPECT_TRUE(res->is_ok());
    }
    set_config_0_finished.store(true);
  });

  dut().runtime().RunUntil([&] {
    std::lock_guard lock(completer_lock);
    return deferred_unconfigure.has_value();
  });

  std::atomic<bool> second_set_config_finished = false;
  auto second_set_config_future = std::async(std::launch::async, [&] {
    auto res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    if (res.ok()) {
      EXPECT_TRUE(res->is_error());
      if (res->is_error()) {
        EXPECT_EQ(res->error_value(), ZX_ERR_CANCELED);
      }
    }
    second_set_config_finished.store(true);
  });

  // Ensure the first queued SET_CONFIGURATION(1) has been dispatched on the driver dispatcher
  // before issuing the superseding SET_CONFIGURATION(1).
  dut().runtime().RunUntil([&] {
    bool has_pending = false;
    dut().RunInDriverContext(
        [&](UsbPeripheral& driver) { has_pending = driver.HasPendingSetConfiguration(); });
    return has_pending;
  });

  std::atomic<bool> third_set_config_finished = false;
  auto third_set_config_future = std::async(std::launch::async, [&] {
    auto res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    if (res.ok()) {
      EXPECT_TRUE(res->is_ok());
    }
    third_set_config_finished.store(true);
  });

  dut().runtime().RunUntil([&] { return second_set_config_finished.load(); });
  second_set_config_future.get();
  EXPECT_EQ(unconfigure_calls.load(), 1u);
  EXPECT_EQ(configure_true_calls.load(), 0u);

  {
    std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> to_complete;
    {
      std::lock_guard lock(completer_lock);
      to_complete = std::move(deferred_unconfigure);
      deferred_unconfigure.reset();
    }
    ASSERT_TRUE(to_complete.has_value());
    to_complete->ReplySuccess();
  }

  dut().runtime().RunUntil(
      [&] { return set_config_0_finished.load() && third_set_config_finished.load(); });
  set_config_0_future.get();
  third_set_config_future.get();
  EXPECT_EQ(unconfigure_calls.load(), 1u);
  EXPECT_EQ(configure_true_calls.load(), 1u);
}

// Verifies that when SetConfigured(true) returns an application error, UsbFunction resets its state
// to kUnconfigured so that the next SET_CONFIGURATION(1) calls SetConfigured(true) directly without
// an extra SetConfigured(false) flap.
TEST_F(UnmanagedUsbPeripheralReadyTest,
       SetConfiguredTrueErrorResetsToUnconfiguredAndNextConfigureSucceeds) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients_res = TransitionToPeripheralReady();
  ASSERT_OK(function_clients_res);
  auto fake_function = function_clients_res.value().fakes[0];
  ASSERT_NE(nullptr, fake_function);

  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  std::atomic<uint32_t> configure_true_calls = 0;
  std::atomic<uint32_t> unconfigure_calls = 0;
  auto callback_cleanup = fit::defer([&] { fake_function->set_on_set_configured_async(nullptr); });
  fake_function->set_on_set_configured_async(
      [&](bool configured, FakeUsbFunction::SetConfiguredCompleterAsync completer) {
        if (!configured) {
          unconfigure_calls.fetch_add(1);
          completer.ReplySuccess();
        } else {
          if (configure_true_calls.fetch_add(1) == 0) {
            completer.ReplyError(ZX_ERR_IO);
          } else {
            completer.ReplySuccess();
          }
        }
      });

  fuchsia_hardware_usb_descriptor::wire::UsbSetup set_config = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 0,
  };
  auto first_res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(first_res.ok()) << first_res.FormatDescription();
  ASSERT_TRUE(first_res->is_error());
  EXPECT_EQ(first_res->error_value(), ZX_ERR_IO);

  auto second_res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(second_res.ok()) << second_res.FormatDescription();
  ASSERT_TRUE(second_res->is_ok());
  EXPECT_EQ(configure_true_calls.load(), 2u);
  EXPECT_EQ(unconfigure_calls.load(), 0u);
}

// Verifies that if the function interface channel closes while kUnconfiguring with queued
// unconfigure completers, all queued completers drain with ZX_OK and disconnect does not hang.
TEST_F(UnmanagedUsbPeripheralReadyTest,
       FunctionChannelCloseWhileUnconfiguringDrainsCompletersAndDisconnectFinishes) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients_res = TransitionToPeripheralReady();
  ASSERT_OK(function_clients_res);
  auto fake_function = function_clients_res.value().fakes[0];
  ASSERT_NE(nullptr, fake_function);

  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  fuchsia_hardware_usb_descriptor::wire::UsbSetup set_config_1 = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 0,
  };
  auto set_res = dci()->Control(set_config_1, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(set_res.ok()) << set_res.FormatDescription();
  ASSERT_TRUE(set_res->is_ok());

  std::mutex completer_lock;
  std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> deferred_unconfigure;
  auto callback_cleanup = fit::defer([&] { fake_function->set_on_set_configured_async(nullptr); });
  fake_function->set_on_set_configured_async(
      [&](bool configured, FakeUsbFunction::SetConfiguredCompleterAsync completer) {
        std::lock_guard lock(completer_lock);
        if (!configured) {
          deferred_unconfigure.emplace(std::move(completer));
        } else {
          completer.ReplySuccess();
        }
      });

  fuchsia_hardware_usb_descriptor::wire::UsbSetup set_config_0 = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 0,
      .w_index = 0,
      .w_length = 0,
  };
  std::atomic<bool> set_config_0_finished = false;
  auto set_config_0_future = std::async(std::launch::async, [&] {
    auto res = dci()->Control(set_config_0, fidl::VectorView<uint8_t>());
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    if (res.ok()) {
      EXPECT_TRUE(res->is_error());
      if (res->is_error()) {
        EXPECT_EQ(res->error_value(), ZX_ERR_CANCELED);
      }
    }
    set_config_0_finished.store(true);
  });

  dut().runtime().RunUntil([&] {
    std::lock_guard lock(completer_lock);
    return deferred_unconfigure.has_value();
  });

  std::atomic<bool> disconnect_finished = false;
  auto disconnect_future = std::async(std::launch::async, [&] {
    EXPECT_OK(dci()->SetConnected(false).status());
    disconnect_finished.store(true);
  });

  WaitForDisconnectEventCount(1);

  // Drop the held SetConfigured(false) completer to close the UsbFunctionInterface channel while
  // both SET_CONFIGURATION(0) and SetConnected(false) have coalesced completers in kUnconfiguring.
  {
    std::lock_guard lock(completer_lock);
    deferred_unconfigure.reset();
  }

  dut().runtime().RunUntil(
      [&] { return set_config_0_finished.load() && disconnect_finished.load(); });
  set_config_0_future.get();
  disconnect_future.get();
  ExpectStateEventual(UsbPeripheral::DeviceState::kWaitForFunctionBind);
}

TEST_F(UnmanagedUsbPeripheralReadyTest, FunctionRemovedIndexNoShift) {
  usb_peripheral_config::Config config;
  config.functions() = {"test", "cdc"};
  StartDriverWithConfig(config);

  auto function_clients = TransitionToPeripheralReady(2);
  ASSERT_OK(function_clients);

  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  // Set configuration to 1 so interface and device control requests are active.
  fdescriptor::wire::UsbSetup set_config = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 0,
  };
  auto set_res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(set_res.ok()) << set_res.FormatDescription();
  ASSERT_TRUE(set_res->is_ok());

  // Unbind the first function (index 0). Function 1 must remain at index 1 without shifting.
  SimulateFunctionUnbind({"function-000"});
  WaitUntilState(UsbPeripheral::DeviceState::kWaitForFunctionBind);
  dut().runtime().RunUntilIdle();

  // Verify that function 0's resources were released and function 1 retains its index and
  // resources.
  this->dut().RunInDriverContext([](UsbPeripheral& driver) {
    EXPECT_TRUE(driver.HasActiveFunctionsForTesting());
    EXPECT_EQ(driver.functions_count_for_testing(), 2u);

    // Function 0 was cleared: allocations are empty.
    auto alloc0 = driver.GetResourceAllocations(0);
    EXPECT_TRUE(alloc0.interface_nums.empty());
    EXPECT_TRUE(alloc0.endpoint_addrs.empty());

    // Function 1 was NOT cleared: index 1 and its allocations remain intact.
    auto alloc1 = driver.GetResourceAllocations(1);
    EXPECT_FALSE(alloc1.interface_nums.empty());
    EXPECT_EQ(alloc1.interface_nums[0], 1u);
    EXPECT_FALSE(alloc1.endpoint_addrs.empty());
  });

  // Re-issuing SET_CONFIGURATION(1) cleanly returns ZX_ERR_BAD_STATE because function 0 is cleared.
  auto set_res2 = dci()->Control(set_config, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(set_res2.ok()) << set_res2.FormatDescription();
  ASSERT_TRUE(set_res2->is_error());
  EXPECT_EQ(set_res2->error_value(), ZX_ERR_BAD_STATE);

  // Unbind the remaining function (index 1). Now all functions have been cleared.
  SimulateFunctionUnbind({"function-001"});
  WaitUntilChildNodeCount(0);
  dut().runtime().RunUntil([&]() {
    size_t count = 1;
    dut().RunInDriverContext(
        [&](UsbPeripheral& driver) { count = driver.functions_count_for_testing(); });
    return count == 0u;
  });

  // All functions are cleared, functions_ vector is emptied, and device stays in
  // kWaitForFunctionBind awaiting re-binding.
  this->dut().RunInDriverContext([](UsbPeripheral& driver) {
    EXPECT_FALSE(driver.HasActiveFunctionsForTesting());
    EXPECT_EQ(driver.functions_count_for_testing(), 0u);
  });
  ExpectState(UsbPeripheral::DeviceState::kWaitForFunctionBind);
}

// Verifies that USB_RECIP_ENDPOINT control requests route through endpoint_map_ to the function
// that owns the endpoint, and that unbinding function 0 releases only its endpoints while
// function 1's endpoints remain mapped to index 1.
TEST_F(UnmanagedUsbPeripheralReadyTest, FunctionRemovedEndpointRoutingNoShift) {
  usb_peripheral_config::Config config;
  config.functions() = {"test", "cdc"};
  StartDriverWithConfig(config);

  auto function_clients = TransitionToPeripheralReady(2);
  ASSERT_OK(function_clients);
  auto fake0 = function_clients.value().fakes[0];
  auto fake1 = function_clients.value().fakes[1];
  ASSERT_NE(nullptr, fake0);
  ASSERT_NE(nullptr, fake1);

  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  fdescriptor::wire::UsbSetup set_config = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 0,
  };
  auto set_res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(set_res.ok()) << set_res.FormatDescription();
  ASSERT_TRUE(set_res->is_ok());

  uint8_t ep0_addr = 0;
  uint8_t ep1_addr = 0;
  this->dut().RunInDriverContext([&](UsbPeripheral& driver) {
    auto alloc0 = driver.GetResourceAllocations(0);
    auto alloc1 = driver.GetResourceAllocations(1);
    ASSERT_FALSE(alloc0.endpoint_addrs.empty());
    ASSERT_FALSE(alloc1.endpoint_addrs.empty());
    ep0_addr = alloc0.endpoint_addrs[0];
    ep1_addr = alloc1.endpoint_addrs[0];
  });
  ASSERT_NE(ep0_addr, ep1_addr);

  auto class_endpoint_setup = [](uint8_t ep_addr) {
    return fdescriptor::wire::UsbSetup{
        .bm_request_type = static_cast<uint8_t>(fdescriptor::EndpointDirection::kIn |
                                                fdescriptor::RequestRecipient::kEndpoint |
                                                fdescriptor::RequestType::kClass),
        .b_request = 0xAB,
        .w_value = 0,
        .w_index = ep_addr,
        .w_length = 3,
    };
  };

  // An endpoint request for function 1's endpoint reaches only function 1.
  auto ctrl1 = dci()->Control(class_endpoint_setup(ep1_addr), fidl::VectorView<uint8_t>());
  ASSERT_TRUE(ctrl1.ok()) << ctrl1.FormatDescription();
  ASSERT_TRUE(ctrl1->is_ok());
  EXPECT_TRUE(fake1->control_called());
  EXPECT_EQ(0xAB, fake1->control_req());
  EXPECT_FALSE(fake0->control_called());

  // An endpoint request for function 0's endpoint reaches function 0.
  auto ctrl0 = dci()->Control(class_endpoint_setup(ep0_addr), fidl::VectorView<uint8_t>());
  ASSERT_TRUE(ctrl0.ok()) << ctrl0.FormatDescription();
  ASSERT_TRUE(ctrl0->is_ok());
  EXPECT_TRUE(fake0->control_called());
  EXPECT_EQ(0xAB, fake0->control_req());

  // Unbind function 0. Its endpoints are released; function 1 keeps its endpoint at index 1.
  SimulateFunctionUnbind({"function-000"});
  WaitUntilState(UsbPeripheral::DeviceState::kWaitForFunctionBind);
  dut().runtime().RunUntilIdle();

  this->dut().RunInDriverContext([&](UsbPeripheral& driver) {
    EXPECT_EQ(driver.functions_count_for_testing(), 2u);
    EXPECT_TRUE(driver.GetResourceAllocations(0).endpoint_addrs.empty());
    auto alloc1 = driver.GetResourceAllocations(1);
    ASSERT_FALSE(alloc1.endpoint_addrs.empty());
    EXPECT_EQ(alloc1.endpoint_addrs[0], ep1_addr);
  });

  // The peripheral was taken offline (configuration reset to 0), so non-EP0 endpoint requests are
  // rejected before any dispatch. Neither the freed endpoint nor function 1's endpoint may be
  // routed to the wrong function.
  auto ctrl0_after = dci()->Control(class_endpoint_setup(ep0_addr), fidl::VectorView<uint8_t>());
  ASSERT_TRUE(ctrl0_after.ok()) << ctrl0_after.FormatDescription();
  ASSERT_TRUE(ctrl0_after->is_error());
  EXPECT_EQ(ctrl0_after->error_value(), ZX_ERR_BAD_STATE);

  auto ctrl1_after = dci()->Control(class_endpoint_setup(ep1_addr), fidl::VectorView<uint8_t>());
  ASSERT_TRUE(ctrl1_after.ok()) << ctrl1_after.FormatDescription();
  ASSERT_TRUE(ctrl1_after->is_error());
  EXPECT_EQ(ctrl1_after->error_value(), ZX_ERR_BAD_STATE);
}

// Verifies that when DCI delivers SetConnected(true) while async StartController() is in flight,
// state transitions kStarting -> kHostConnected, and once StartController() succeeds state remains
// kHostConnected (not overwritten with kPeripheralReady) and FunctionRegistered is emitted.
TEST_F(UnmanagedUsbPeripheralReadyTest, SetConnectedTrueDuringInFlightStartControllerSuccess) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto fake_events = std::make_shared<FakeEvents>();
  RegisterFakeEvents(fake_events);
  auto events_cleanup = fit::defer([&] { fake_events->Unbind(); });

  WaitForChildNode("function-000");
  auto fn_client_res = ConnectFunction("function-000");
  ASSERT_OK(fn_client_res);
  auto bind_res = BindFakeFunction();
  ASSERT_OK(bind_res);
  auto [fake_function, fake_function_ep] = std::move(bind_res.value());
  auto desc_res = CreateTestRawFunctionDescriptors(fn_client_res.value());
  ASSERT_OK(desc_res);

  std::mutex start_lock;
  std::optional<FakeDevice::StartControllerCompleterAsync> held_start;
  auto start_cleanup = fit::defer([&] {
    dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
      env.dci().set_on_start_controller_async(nullptr);
    });
    std::optional<FakeDevice::StartControllerCompleterAsync> to_reply;
    {
      std::lock_guard lock(start_lock);
      to_reply = std::move(held_start);
      held_start.reset();
    }
    if (to_reply.has_value()) {
      to_reply->ReplyError(ZX_ERR_CANCELED);
    }
  });
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().set_on_start_controller_async(
        [&](FakeDevice::StartControllerCompleterAsync completer) {
          std::lock_guard lock(start_lock);
          held_start.emplace(std::move(completer));
        });
  });

  fidl::WireSharedClient<ffunction::UsbFunction> fn_async(
      fn_client_res.value().TakeClientEnd(), fdf::Dispatcher::GetCurrent()->async_dispatcher());
  bool configure_completed = false;
  zx_status_t configure_status = ZX_ERR_INTERNAL;
  fn_async
      ->Configure(fidl::VectorView<uint8_t>::FromExternal(desc_res.value()),
                  std::move(fake_function_ep))
      .ThenExactlyOnce([&](fidl::WireUnownedResult<ffunction::UsbFunction::Configure>& res) {
        ASSERT_TRUE(res.ok()) << res.FormatDescription();
        configure_status = res->is_ok() ? ZX_OK : res->error_value();
        configure_completed = true;
      });

  dut().runtime().RunUntil([&] {
    std::lock_guard lock(start_lock);
    return held_start.has_value();
  });
  ExpectState(UsbPeripheral::DeviceState::kStarting);
  EXPECT_FALSE(configure_completed);
  EXPECT_EQ(fake_events->registered_count(), 0u);

  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);
  EXPECT_FALSE(configure_completed);

  {
    std::optional<FakeDevice::StartControllerCompleterAsync> to_reply;
    {
      std::lock_guard lock(start_lock);
      to_reply = std::move(held_start);
      held_start.reset();
    }
    ASSERT_TRUE(to_reply.has_value());
    dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
      env.dci().set_on_start_controller_async(nullptr);
      env.dci().set_controller_started(true);
    });
    to_reply->ReplySuccess();
  }

  dut().runtime().RunUntil([&] { return configure_completed; });
  EXPECT_OK(configure_status);
  fake_events->WaitUntilRegistered(dut().runtime(), 1);
  EXPECT_EQ(fake_events->registered_count(), 1u);
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);
  ExpectControllerStarted(true);
}

// Verifies that when SetConnected(true) transitions kStarting -> kHostConnected while
// StartController() is in flight and StartController() subsequently fails, state cleanly rolls
// back to kWaitForFunctionBind, Configure() returns the error, and a subsequent Configure() retry
// succeeds.
TEST_F(UnmanagedUsbPeripheralReadyTest,
       SetConnectedTrueDuringInFlightStartControllerFailureAndRetry) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto fake_events = std::make_shared<FakeEvents>();
  RegisterFakeEvents(fake_events);
  auto events_cleanup = fit::defer([&] { fake_events->Unbind(); });

  WaitForChildNode("function-000");
  auto fn_client_res = ConnectFunction("function-000");
  ASSERT_OK(fn_client_res);
  auto bind_res = BindFakeFunction();
  ASSERT_OK(bind_res);
  auto [fake_function, fake_function_ep] = std::move(bind_res.value());
  auto desc_res = CreateTestRawFunctionDescriptors(fn_client_res.value());
  ASSERT_OK(desc_res);

  std::mutex start_lock;
  std::optional<FakeDevice::StartControllerCompleterAsync> held_start;
  auto start_cleanup = fit::defer([&] {
    dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
      env.dci().set_on_start_controller_async(nullptr);
    });
    std::optional<FakeDevice::StartControllerCompleterAsync> to_reply;
    {
      std::lock_guard lock(start_lock);
      to_reply = std::move(held_start);
      held_start.reset();
    }
    if (to_reply.has_value()) {
      to_reply->ReplyError(ZX_ERR_CANCELED);
    }
  });
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().set_on_start_controller_async(
        [&](FakeDevice::StartControllerCompleterAsync completer) {
          std::lock_guard lock(start_lock);
          held_start.emplace(std::move(completer));
        });
  });

  fidl::WireSharedClient<ffunction::UsbFunction> fn_async(
      fn_client_res.value().TakeClientEnd(), fdf::Dispatcher::GetCurrent()->async_dispatcher());
  bool configure_completed = false;
  zx_status_t configure_status = ZX_OK;
  fn_async
      ->Configure(fidl::VectorView<uint8_t>::FromExternal(desc_res.value()),
                  std::move(fake_function_ep))
      .ThenExactlyOnce([&](fidl::WireUnownedResult<ffunction::UsbFunction::Configure>& res) {
        ASSERT_TRUE(res.ok()) << res.FormatDescription();
        configure_status = res->is_ok() ? ZX_OK : res->error_value();
        configure_completed = true;
      });

  dut().runtime().RunUntil([&] {
    std::lock_guard lock(start_lock);
    return held_start.has_value();
  });
  ExpectState(UsbPeripheral::DeviceState::kStarting);

  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  {
    std::optional<FakeDevice::StartControllerCompleterAsync> to_reply;
    {
      std::lock_guard lock(start_lock);
      to_reply = std::move(held_start);
      held_start.reset();
    }
    ASSERT_TRUE(to_reply.has_value());
    dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
      env.dci().set_on_start_controller_async(nullptr);
    });
    to_reply->ReplyError(ZX_ERR_IO_NOT_PRESENT);
  }

  dut().runtime().RunUntil([&] { return configure_completed; });
  EXPECT_STATUS(configure_status, ZX_ERR_IO_NOT_PRESENT);
  ExpectState(UsbPeripheral::DeviceState::kWaitForFunctionBind);
  ExpectControllerStarted(false);
  EXPECT_EQ(fake_events->registered_count(), 0u);
  ASSERT_OK(fake_function->WaitUntilUnbound(zx::duration::infinite()));

  // Subsequent Configure() retry with a fresh function interface must succeed.
  auto retry_bind_res = BindFakeFunction();
  ASSERT_OK(retry_bind_res);
  auto [retry_fake, retry_ep] = std::move(retry_bind_res.value());
  bool retry_completed = false;
  zx_status_t retry_status = ZX_ERR_INTERNAL;
  fn_async
      ->Configure(fidl::VectorView<uint8_t>::FromExternal(desc_res.value()), std::move(retry_ep))
      .ThenExactlyOnce([&](fidl::WireUnownedResult<ffunction::UsbFunction::Configure>& res) {
        ASSERT_TRUE(res.ok()) << res.FormatDescription();
        retry_status = res->is_ok() ? ZX_OK : res->error_value();
        retry_completed = true;
      });

  dut().runtime().RunUntil([&] { return retry_completed; });
  EXPECT_OK(retry_status);
  fake_events->WaitUntilRegistered(dut().runtime(), 1);
  ExpectState(UsbPeripheral::DeviceState::kPeripheralReady);
  ExpectControllerStarted(true);
}

// Verifies that Deconfigure() arriving while async StartController() is in flight transitions to
// kUnregisteringFunction and queues StopController() on pending_stop_callbacks_ until
// StartController() completes, then stops the controller cleanly without emitting
// FunctionRegistered.
TEST_F(UnmanagedUsbPeripheralReadyTest, DeconfigureDuringInFlightStartControllerQueuesStop) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto fake_events = std::make_shared<FakeEvents>();
  RegisterFakeEvents(fake_events);
  auto events_cleanup = fit::defer([&] { fake_events->Unbind(); });

  WaitForChildNode("function-000");
  auto fn_client_res = ConnectFunction("function-000");
  ASSERT_OK(fn_client_res);
  auto bind_res = BindFakeFunction();
  ASSERT_OK(bind_res);
  auto [fake_function, fake_function_ep] = std::move(bind_res.value());
  auto desc_res = CreateTestRawFunctionDescriptors(fn_client_res.value());
  ASSERT_OK(desc_res);

  std::mutex start_lock;
  std::optional<FakeDevice::StartControllerCompleterAsync> held_start;
  std::atomic<uint32_t> stop_controller_calls{0};
  auto hooks_cleanup = fit::defer([&] {
    dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
      env.dci().set_on_start_controller_async(nullptr);
      env.dci().set_on_stop_controller(nullptr);
    });
    std::optional<FakeDevice::StartControllerCompleterAsync> to_reply;
    {
      std::lock_guard lock(start_lock);
      to_reply = std::move(held_start);
      held_start.reset();
    }
    if (to_reply.has_value()) {
      to_reply->ReplyError(ZX_ERR_CANCELED);
    }
  });
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().set_on_start_controller_async(
        [&](FakeDevice::StartControllerCompleterAsync completer) {
          std::lock_guard lock(start_lock);
          held_start.emplace(std::move(completer));
        });
    env.dci().set_on_stop_controller([&] { stop_controller_calls.fetch_add(1); });
  });

  fidl::WireSharedClient<ffunction::UsbFunction> fn_async(
      fn_client_res.value().TakeClientEnd(), fdf::Dispatcher::GetCurrent()->async_dispatcher());
  bool configure_completed = false;
  zx_status_t configure_status = ZX_ERR_INTERNAL;
  fn_async
      ->Configure(fidl::VectorView<uint8_t>::FromExternal(desc_res.value()),
                  std::move(fake_function_ep))
      .ThenExactlyOnce([&](fidl::WireUnownedResult<ffunction::UsbFunction::Configure>& res) {
        ASSERT_TRUE(res.ok()) << res.FormatDescription();
        configure_status = res->is_ok() ? ZX_OK : res->error_value();
        configure_completed = true;
      });

  dut().runtime().RunUntil([&] {
    std::lock_guard lock(start_lock);
    return held_start.has_value();
  });
  ExpectState(UsbPeripheral::DeviceState::kStarting);

  bool deconfigure_completed = false;
  zx_status_t deconfigure_status = ZX_ERR_INTERNAL;
  fn_async->Deconfigure().ThenExactlyOnce(
      [&](fidl::WireUnownedResult<ffunction::UsbFunction::Deconfigure>& res) {
        ASSERT_TRUE(res.ok()) << res.FormatDescription();
        deconfigure_status = res->is_ok() ? ZX_OK : res->error_value();
        deconfigure_completed = true;
      });

  // Waiting for unconfigure_all_count == 1 guarantees FunctionUnregistered has finished the
  // unconfigure batch and invoked StopController(), queueing onto pending_stop_callbacks_.
  WaitForUnconfigureAllCount(1);
  ExpectState(UsbPeripheral::DeviceState::kUnregisteringFunction);
  EXPECT_EQ(stop_controller_calls.load(), 0u);
  EXPECT_FALSE(deconfigure_completed);
  EXPECT_FALSE(configure_completed);

  {
    std::optional<FakeDevice::StartControllerCompleterAsync> to_reply;
    {
      std::lock_guard lock(start_lock);
      to_reply = std::move(held_start);
      held_start.reset();
    }
    ASSERT_TRUE(to_reply.has_value());
    dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
      env.dci().set_on_start_controller_async(nullptr);
      env.dci().set_controller_started(true);
    });
    to_reply->ReplySuccess();
  }

  dut().runtime().RunUntil([&] { return configure_completed && deconfigure_completed; });
  EXPECT_OK(configure_status);
  EXPECT_OK(deconfigure_status);
  EXPECT_EQ(stop_controller_calls.load(), 1u);
  EXPECT_EQ(fake_events->registered_count(), 0u);
  ExpectState(UsbPeripheral::DeviceState::kWaitForFunctionBind);
  ExpectControllerStarted(false);
}

// Verifies that ClearFunctions() arriving while async StartController() is in flight queues
// StopController() on pending_stop_callbacks_ and completes teardown cleanly once StartController()
// replies.
TEST_F(UnmanagedUsbPeripheralReadyTest, ClearFunctionsDuringInFlightStartControllerQueuesStop) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto fake_events = std::make_shared<FakeEvents>();
  RegisterFakeEvents(fake_events);
  auto events_cleanup = fit::defer([&] { fake_events->Unbind(); });

  WaitForChildNode("function-000");
  auto fn_client_res = ConnectFunction("function-000");
  ASSERT_OK(fn_client_res);
  auto bind_res = BindFakeFunction();
  ASSERT_OK(bind_res);
  auto [fake_function, fake_function_ep] = std::move(bind_res.value());
  auto desc_res = CreateTestRawFunctionDescriptors(fn_client_res.value());
  ASSERT_OK(desc_res);

  std::mutex start_lock;
  std::optional<FakeDevice::StartControllerCompleterAsync> held_start;
  std::atomic<uint32_t> stop_controller_calls{0};
  auto hooks_cleanup = fit::defer([&] {
    dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
      env.dci().set_on_start_controller_async(nullptr);
      env.dci().set_on_stop_controller(nullptr);
    });
    std::optional<FakeDevice::StartControllerCompleterAsync> to_reply;
    {
      std::lock_guard lock(start_lock);
      to_reply = std::move(held_start);
      held_start.reset();
    }
    if (to_reply.has_value()) {
      to_reply->ReplyError(ZX_ERR_CANCELED);
    }
  });
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().set_on_start_controller_async(
        [&](FakeDevice::StartControllerCompleterAsync completer) {
          std::lock_guard lock(start_lock);
          held_start.emplace(std::move(completer));
        });
    env.dci().set_on_stop_controller([&] { stop_controller_calls.fetch_add(1); });
  });

  fidl::WireSharedClient<ffunction::UsbFunction> fn_async(
      fn_client_res.value().TakeClientEnd(), fdf::Dispatcher::GetCurrent()->async_dispatcher());
  bool configure_completed = false;
  zx_status_t configure_status = ZX_ERR_INTERNAL;
  fn_async
      ->Configure(fidl::VectorView<uint8_t>::FromExternal(desc_res.value()),
                  std::move(fake_function_ep))
      .ThenExactlyOnce([&](fidl::WireUnownedResult<ffunction::UsbFunction::Configure>& res) {
        ASSERT_TRUE(res.ok()) << res.FormatDescription();
        configure_status = res->is_ok() ? ZX_OK : res->error_value();
        configure_completed = true;
      });

  dut().runtime().RunUntil([&] {
    std::lock_guard lock(start_lock);
    return held_start.has_value();
  });
  ExpectState(UsbPeripheral::DeviceState::kStarting);

  auto periph_client_res = ConnectPeripheral();
  ASSERT_OK(periph_client_res);
  fidl::WireSharedClient<fperipheral::Device> periph_async(
      periph_client_res.value().TakeClientEnd(), fdf::Dispatcher::GetCurrent()->async_dispatcher());
  bool clear_completed = false;
  periph_async->ClearFunctions().ThenExactlyOnce(
      [&](fidl::WireUnownedResult<fperipheral::Device::ClearFunctions>& res) {
        ASSERT_TRUE(res.ok()) << res.FormatDescription();
        clear_completed = true;
      });

  // Waiting for unconfigure_all_count == 1 guarantees ClearFunctions' unconfigure batch finished
  // and CompleteFunctionsTeardown() called StopController(), queueing on pending_stop_callbacks_.
  WaitForUnconfigureAllCount(1);
  ExpectState(UsbPeripheral::DeviceState::kClearingFunctions);
  EXPECT_EQ(stop_controller_calls.load(), 0u);
  EXPECT_FALSE(clear_completed);
  EXPECT_FALSE(configure_completed);

  {
    std::optional<FakeDevice::StartControllerCompleterAsync> to_reply;
    {
      std::lock_guard lock(start_lock);
      to_reply = std::move(held_start);
      held_start.reset();
    }
    ASSERT_TRUE(to_reply.has_value());
    dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
      env.dci().set_on_start_controller_async(nullptr);
      env.dci().set_controller_started(true);
    });
    to_reply->ReplySuccess();
  }

  dut().runtime().RunUntil([&] { return configure_completed && clear_completed; });
  EXPECT_OK(configure_status);
  EXPECT_EQ(stop_controller_calls.load(), 1u);
  EXPECT_EQ(fake_events->registered_count(), 0u);
  ExpectState(UsbPeripheral::DeviceState::kNoConfiguration);
  ExpectControllerStarted(false);
}

// Verifies that when StartController() fails while an unconfigure batch (from ClearFunctions()) is
// in flight on the registering function, UsbFunction's error cleanup drains
// pending_unconfigure_completers_ cleanly without hanging even if the function driver never replies
// to SetConfigured(false).
TEST_F(UnmanagedUsbPeripheralReadyTest,
       StartControllerFailureWhileUnconfigureInFlightDrainsPendingUnconfigures) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  WaitForChildNode("function-000");
  auto fn_client_res = ConnectFunction("function-000");
  ASSERT_OK(fn_client_res);
  auto bind_res = BindFakeFunction();
  ASSERT_OK(bind_res);
  auto [fake_function, fake_function_ep] = std::move(bind_res.value());
  auto desc_res = CreateTestRawFunctionDescriptors(fn_client_res.value());
  ASSERT_OK(desc_res);

  std::mutex lock;
  std::optional<FakeDevice::StartControllerCompleterAsync> held_start;
  std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> held_unconfigure;
  auto cleanup = fit::defer([&] {
    fake_function->set_on_set_configured_async(nullptr);
    dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
      env.dci().set_on_start_controller_async(nullptr);
    });
    std::optional<FakeDevice::StartControllerCompleterAsync> start_to_reply;
    std::optional<FakeUsbFunction::SetConfiguredCompleterAsync> unconf_to_reply;
    {
      std::lock_guard guard(lock);
      start_to_reply = std::move(held_start);
      held_start.reset();
      unconf_to_reply = std::move(held_unconfigure);
      held_unconfigure.reset();
    }
    if (start_to_reply.has_value()) {
      start_to_reply->ReplyError(ZX_ERR_CANCELED);
    }
    if (unconf_to_reply.has_value()) {
      unconf_to_reply->ReplySuccess();
    }
  });

  fake_function->set_on_set_configured_async(
      [&](bool configured, FakeUsbFunction::SetConfiguredCompleterAsync completer) {
        if (!configured) {
          std::lock_guard guard(lock);
          held_unconfigure.emplace(std::move(completer));
        } else {
          completer.ReplySuccess();
        }
      });
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().set_on_start_controller_async(
        [&](FakeDevice::StartControllerCompleterAsync completer) {
          std::lock_guard guard(lock);
          held_start.emplace(std::move(completer));
        });
  });

  fidl::WireSharedClient<ffunction::UsbFunction> fn_async(
      fn_client_res.value().TakeClientEnd(), fdf::Dispatcher::GetCurrent()->async_dispatcher());
  bool configure_completed = false;
  zx_status_t configure_status = ZX_OK;
  fn_async
      ->Configure(fidl::VectorView<uint8_t>::FromExternal(desc_res.value()),
                  std::move(fake_function_ep))
      .ThenExactlyOnce([&](fidl::WireUnownedResult<ffunction::UsbFunction::Configure>& res) {
        ASSERT_TRUE(res.ok()) << res.FormatDescription();
        configure_status = res->is_ok() ? ZX_OK : res->error_value();
        configure_completed = true;
      });

  dut().runtime().RunUntil([&] {
    std::lock_guard guard(lock);
    return held_start.has_value();
  });
  ExpectState(UsbPeripheral::DeviceState::kStarting);

  auto periph_client_res = ConnectPeripheral();
  ASSERT_OK(periph_client_res);
  fidl::WireSharedClient<fperipheral::Device> periph_async(
      periph_client_res.value().TakeClientEnd(), fdf::Dispatcher::GetCurrent()->async_dispatcher());
  bool clear_completed = false;
  periph_async->ClearFunctions().ThenExactlyOnce(
      [&](fidl::WireUnownedResult<fperipheral::Device::ClearFunctions>& res) {
        ASSERT_TRUE(res.ok()) << res.FormatDescription();
        clear_completed = true;
      });

  // Wait until ClearFunctions' unconfigure batch is actively held on the registering function.
  dut().runtime().RunUntil([&] {
    std::lock_guard guard(lock);
    return held_unconfigure.has_value();
  });
  ExpectState(UsbPeripheral::DeviceState::kClearingFunctions);
  EXPECT_FALSE(configure_completed);
  EXPECT_FALSE(clear_completed);

  // Fail StartController() WITHOUT replying to held_unconfigure; pending_unconfigure_completers_
  // must still drain immediately so ClearFunctions() completes without hanging.
  {
    std::optional<FakeDevice::StartControllerCompleterAsync> to_reply;
    {
      std::lock_guard guard(lock);
      to_reply = std::move(held_start);
      held_start.reset();
    }
    ASSERT_TRUE(to_reply.has_value());
    to_reply->ReplyError(ZX_ERR_IO_NOT_PRESENT);
  }

  dut().runtime().RunUntil([&] { return configure_completed && clear_completed; });
  EXPECT_STATUS(configure_status, ZX_ERR_IO_NOT_PRESENT);
  ExpectState(UsbPeripheral::DeviceState::kNoConfiguration);
  ExpectControllerStarted(false);
}

// Verifies that overlapping StopController() calls (FunctionUnregistered from two functions plus
// ClearFunctions) coalesce onto pending_stop_callbacks_ so only one DCI StopController() RPC is
// issued and all callers complete once DCI replies.
TEST_F(UnmanagedUsbPeripheralReadyTest, OverlappingStopControllerCallsCoalesceAndAllComplete) {
  usb_peripheral_config::Config config;
  config.functions() = {"test", "cdc"};
  StartDriverWithConfig(config);

  auto function_clients_res = TransitionToPeripheralReady(2);
  ASSERT_OK(function_clients_res);

  std::mutex stop_lock;
  std::optional<FakeDevice::StopControllerCompleterAsync> held_stop;
  std::atomic<uint32_t> stop_controller_calls{0};
  auto stop_cleanup = fit::defer([&] {
    dut().RunInEnvironmentTypeContext(
        [](UsbPeripheralTestEnvironment& env) { env.dci().set_on_stop_controller_async(nullptr); });
    std::optional<FakeDevice::StopControllerCompleterAsync> to_reply;
    {
      std::lock_guard lock(stop_lock);
      to_reply = std::move(held_stop);
      held_stop.reset();
    }
    if (to_reply.has_value()) {
      to_reply->ReplySuccess();
    }
  });
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().set_on_stop_controller_async([&](FakeDevice::StopControllerCompleterAsync completer) {
      stop_controller_calls.fetch_add(1);
      std::lock_guard lock(stop_lock);
      held_stop.emplace(std::move(completer));
    });
  });

  fidl::WireSharedClient<ffunction::UsbFunction> fn0_async(
      function_clients_res.value().clients[0].TakeClientEnd(),
      fdf::Dispatcher::GetCurrent()->async_dispatcher());
  fidl::WireSharedClient<ffunction::UsbFunction> fn1_async(
      function_clients_res.value().clients[1].TakeClientEnd(),
      fdf::Dispatcher::GetCurrent()->async_dispatcher());
  auto periph_client_res = ConnectPeripheral();
  ASSERT_OK(periph_client_res);
  fidl::WireSharedClient<fperipheral::Device> periph_async(
      periph_client_res.value().TakeClientEnd(), fdf::Dispatcher::GetCurrent()->async_dispatcher());

  bool deconf0_done = false;
  zx_status_t deconf0_status = ZX_ERR_INTERNAL;
  fn0_async->Deconfigure().ThenExactlyOnce(
      [&](fidl::WireUnownedResult<ffunction::UsbFunction::Deconfigure>& res) {
        ASSERT_TRUE(res.ok()) << res.FormatDescription();
        deconf0_status = res->is_ok() ? ZX_OK : res->error_value();
        deconf0_done = true;
      });

  dut().runtime().RunUntil([&] {
    std::lock_guard lock(stop_lock);
    return held_stop.has_value();
  });
  EXPECT_EQ(stop_controller_calls.load(), 1u);
  ExpectState(UsbPeripheral::DeviceState::kUnregisteringFunction);
  EXPECT_FALSE(deconf0_done);

  // Second function Deconfigure() while StopController() is in flight coalesces via
  // wait_for_stop_only onto pending_stop_callbacks_.
  bool deconf1_done = false;
  zx_status_t deconf1_status = ZX_ERR_INTERNAL;
  fn1_async->Deconfigure().ThenExactlyOnce(
      [&](fidl::WireUnownedResult<ffunction::UsbFunction::Deconfigure>& res) {
        ASSERT_TRUE(res.ok()) << res.FormatDescription();
        deconf1_status = res->is_ok() ? ZX_OK : res->error_value();
        deconf1_done = true;
      });
  dut().runtime().RunUntil([&] {
    bool fn1_registered = true;
    dut().RunInDriverContext([&](UsbPeripheral& peripheral) {
      auto hierarchy = usb_inspect::ReadHierarchyFromInspector(peripheral.inspector());
      const auto* fn1_node = hierarchy.GetByPath({"usb-peripheral", "functions", "function-001"});
      if (fn1_node != nullptr) {
        const auto* prop = fn1_node->node().get_property<inspect::BoolPropertyValue>("registered");
        if (prop != nullptr) {
          fn1_registered = prop->value();
        }
      }
    });
    return !fn1_registered;
  });
  EXPECT_EQ(stop_controller_calls.load(), 1u);
  EXPECT_FALSE(deconf1_done);

  // ClearFunctions() while StopController() is in flight also coalesces onto
  // pending_stop_callbacks_.
  bool clear_done = false;
  periph_async->ClearFunctions().ThenExactlyOnce(
      [&](fidl::WireUnownedResult<fperipheral::Device::ClearFunctions>& res) {
        ASSERT_TRUE(res.ok()) << res.FormatDescription();
        clear_done = true;
      });
  WaitForUnconfigureAllCount(2);
  ExpectState(UsbPeripheral::DeviceState::kClearingFunctions);
  EXPECT_EQ(stop_controller_calls.load(), 1u);
  EXPECT_FALSE(deconf0_done);
  EXPECT_FALSE(deconf1_done);
  EXPECT_FALSE(clear_done);

  {
    std::optional<FakeDevice::StopControllerCompleterAsync> to_reply;
    {
      std::lock_guard lock(stop_lock);
      to_reply = std::move(held_stop);
      held_stop.reset();
    }
    ASSERT_TRUE(to_reply.has_value());
    dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
      env.dci().set_on_stop_controller_async(nullptr);
      env.dci().set_controller_started(false);
    });
    to_reply->ReplySuccess();
  }

  dut().runtime().RunUntil([&] { return deconf0_done && deconf1_done && clear_done; });
  EXPECT_OK(deconf0_status);
  EXPECT_OK(deconf1_status);
  EXPECT_EQ(stop_controller_calls.load(), 1u);
  ExpectState(UsbPeripheral::DeviceState::kNoConfiguration);
  ExpectControllerStarted(false);
}

// Verifies that a second SET_CONFIGURATION arriving while async ClearEndpointStalls() is in flight
// is deferred via configuring_functions_ / pending_set_configuration_ and executes sequentially
// only after stall clearing finishes.
TEST_F(UsbPeripheralReadyTest, SetConfigurationDeferredWhileClearEndpointStallsInFlight) {
  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);
  FakeUsbFunction& fake_function = *function_clients_.fakes[0];

  // Enable the 2 allocated endpoints without re-configuring them during SetConfigured() so
  // SetConfiguration(1) exercises the fallback ClearEndpointStalls() path for both endpoints.
  std::vector<uint8_t> allocated_eps;
  dut().RunInDriverContext([&](UsbPeripheral& driver) {
    allocated_eps = driver.GetResourceAllocations(0).endpoint_addrs;
  });
  ASSERT_EQ(allocated_eps.size(), 2u);
  for (uint8_t ep_addr : allocated_eps) {
    fidl::Arena ep_arena;
    ffunction::wire::EndpointDescriptor ep_desc = {
        .bm_attributes = 2,
        .w_max_packet_size = 512,
        .b_interval = 0,
    };
    auto cfg =
        ffunction::wire::EndpointConfiguration::Builder(ep_arena).descriptor(ep_desc).Build();
    auto res = function_clients_.clients[0]->ConfigureEndpoint(ep_addr, cfg);
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_OK(res.value());
  }

  std::mutex stall_lock;
  std::vector<FakeDevice::EndpointClearStallCompleterAsync> held_clear_stalls;
  auto stall_cleanup = fit::defer([&] {
    dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
      env.dci().set_on_endpoint_clear_stall_async(nullptr);
    });
    std::vector<FakeDevice::EndpointClearStallCompleterAsync> to_reply;
    {
      std::lock_guard lock(stall_lock);
      to_reply = std::move(held_clear_stalls);
      held_clear_stalls.clear();
    }
    for (auto& completer : to_reply) {
      completer.ReplySuccess();
    }
  });
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().set_on_endpoint_clear_stall_async(
        [&](uint8_t, FakeDevice::EndpointClearStallCompleterAsync completer) {
          std::lock_guard lock(stall_lock);
          held_clear_stalls.push_back(std::move(completer));
        });
  });

  fdescriptor::wire::UsbSetup set_config = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 0,
  };

  std::atomic<bool> first_finished{false};
  auto first_future = std::async(std::launch::async, [&] {
    auto res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    if (res.ok()) {
      EXPECT_TRUE(res->is_ok());
    }
    first_finished.store(true);
  });

  // UsbPeripheralReadyTest allocates 2 endpoints (OUT and IN).
  dut().runtime().RunUntil([&] {
    std::lock_guard lock(stall_lock);
    return held_clear_stalls.size() == 2u;
  });
  EXPECT_FALSE(first_finished.load());
  ASSERT_EQ(fake_function.configured_history().size(), 1u);
  EXPECT_TRUE(fake_function.configured_history()[0]);

  std::atomic<bool> second_finished{false};
  auto second_future = std::async(std::launch::async, [&] {
    auto res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    if (res.ok()) {
      EXPECT_TRUE(res->is_ok());
    }
    second_finished.store(true);
  });

  dut().runtime().RunUntil([&] {
    bool has_pending = false;
    dut().RunInDriverContext(
        [&](UsbPeripheral& driver) { has_pending = driver.HasPendingSetConfiguration(); });
    return has_pending;
  });
  EXPECT_FALSE(first_finished.load());
  EXPECT_FALSE(second_finished.load());
  // The second SET_CONFIGURATION must not execute out-of-order while stall clearing is in flight.
  EXPECT_EQ(fake_function.configured_history().size(), 1u);

  stall_cleanup.call();

  dut().runtime().RunUntil([&] { return first_finished.load() && second_finished.load(); });
  first_future.get();
  second_future.get();

  auto history = fake_function.configured_history();
  ASSERT_EQ(history.size(), 3u);
  EXPECT_TRUE(history[0]);
  EXPECT_FALSE(history[1]);
  EXPECT_TRUE(history[2]);

  dut().RunInDriverContext(
      [](UsbPeripheral& driver) { EXPECT_FALSE(driver.HasPendingSetConfiguration()); });
}

// Verifies that SetConnected(false) arriving while ClearEndpointStalls() is in flight cancels a
// queued SET_CONFIGURATION with ZX_ERR_CANCELED and does not re-configure the device after
// disconnect.
TEST_F(UsbPeripheralReadyTest, DisconnectDuringClearEndpointStallsCancelsQueuedSetConfiguration) {
  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);
  FakeUsbFunction& fake_function = *function_clients_.fakes[0];

  // Enable the 2 allocated endpoints without re-configuring them during SetConfigured() so
  // SetConfiguration(1) exercises the fallback ClearEndpointStalls() path for both endpoints.
  std::vector<uint8_t> allocated_eps;
  dut().RunInDriverContext([&](UsbPeripheral& driver) {
    allocated_eps = driver.GetResourceAllocations(0).endpoint_addrs;
  });
  ASSERT_EQ(allocated_eps.size(), 2u);
  for (uint8_t ep_addr : allocated_eps) {
    fidl::Arena ep_arena;
    ffunction::wire::EndpointDescriptor ep_desc = {
        .bm_attributes = 2,
        .w_max_packet_size = 512,
        .b_interval = 0,
    };
    auto cfg =
        ffunction::wire::EndpointConfiguration::Builder(ep_arena).descriptor(ep_desc).Build();
    auto res = function_clients_.clients[0]->ConfigureEndpoint(ep_addr, cfg);
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_OK(res.value());
  }

  std::mutex stall_lock;
  std::vector<FakeDevice::EndpointClearStallCompleterAsync> held_clear_stalls;
  auto stall_cleanup = fit::defer([&] {
    dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
      env.dci().set_on_endpoint_clear_stall_async(nullptr);
    });
    std::vector<FakeDevice::EndpointClearStallCompleterAsync> to_reply;
    {
      std::lock_guard lock(stall_lock);
      to_reply = std::move(held_clear_stalls);
      held_clear_stalls.clear();
    }
    for (auto& completer : to_reply) {
      completer.ReplySuccess();
    }
  });
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().set_on_endpoint_clear_stall_async(
        [&](uint8_t, FakeDevice::EndpointClearStallCompleterAsync completer) {
          std::lock_guard lock(stall_lock);
          held_clear_stalls.push_back(std::move(completer));
        });
  });

  fdescriptor::wire::UsbSetup set_config = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 0,
  };

  std::atomic<bool> first_finished{false};
  auto first_future = std::async(std::launch::async, [&] {
    auto res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    first_finished.store(true);
  });

  dut().runtime().RunUntil([&] {
    std::lock_guard lock(stall_lock);
    return held_clear_stalls.size() == 2u;
  });

  std::atomic<bool> second_finished{false};
  std::atomic<zx_status_t> second_status{ZX_OK};
  auto second_future = std::async(std::launch::async, [&] {
    auto res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    if (res.ok()) {
      second_status.store(res->is_ok() ? ZX_OK : res->error_value());
    }
    second_finished.store(true);
  });

  dut().runtime().RunUntil([&] {
    bool has_pending = false;
    dut().RunInDriverContext(
        [&](UsbPeripheral& driver) { has_pending = driver.HasPendingSetConfiguration(); });
    return has_pending;
  });

  // Disconnect while ClearEndpointStalls() is still in flight.
  ASSERT_OK(dci()->SetConnected(false).status());
  dut().runtime().RunUntil([&] { return second_finished.load(); });
  second_future.get();
  EXPECT_STATUS(second_status.load(), ZX_ERR_CANCELED);
  ExpectState(UsbPeripheral::DeviceState::kPeripheralReady);
  EXPECT_FALSE(first_finished.load());

  // Release the held ClearEndpointStalls() calls; device must remain unconfigured.
  stall_cleanup.call();
  dut().runtime().RunUntil([&] { return first_finished.load(); });
  first_future.get();

  auto history = fake_function.configured_history();
  ASSERT_EQ(history.size(), 2u);
  EXPECT_TRUE(history[0]);
  EXPECT_FALSE(history[1]);
  EXPECT_FALSE(fake_function.configured());
  ExpectState(UsbPeripheral::DeviceState::kPeripheralReady);

  fdescriptor::wire::UsbSetup get_config = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestIn,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetConfiguration),
      .w_value = 0,
      .w_index = 0,
      .w_length = 1,
  };
  auto get_res = dci()->Control(get_config, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(get_res.ok()) << get_res.FormatDescription();
  ASSERT_TRUE(get_res->is_ok());
  ASSERT_EQ(get_res->value()->read.size(), 1u);
  EXPECT_EQ(get_res->value()->read[0], 0u);

  // Confirm configuring_functions_ was cleared and a later reconnect + SET_CONFIGURATION succeeds.
  ASSERT_OK(dci()->SetConnected(true).status());
  auto reconfig_res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(reconfig_res.ok()) << reconfig_res.FormatDescription();
  ASSERT_TRUE(reconfig_res->is_ok());
}

// Verifies that DCI returning domain ZX_ERR_CANCELED from StopController() and CancelAll() during
// ClearFunctions() still finishes teardown cleanly without wedging clear_in_progress_ or
// stop_in_progress_.
TEST_F(UnmanagedUsbPeripheralReadyTest,
       ClearFunctionsCompletesWhenStopControllerAndCancelAllReturnCanceled) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients_res = TransitionToPeripheralReady();
  ASSERT_OK(function_clients_res);

  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    env.dci().set_fail_stop_status(ZX_ERR_CANCELED);
    env.dci().set_fail_disconnect_status(ZX_ERR_NOT_SUPPORTED);
    env.dci().fail_cancel_all_status_.store(ZX_ERR_CANCELED);
  });
  auto reset_errors = fit::defer([&] {
    dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
      env.dci().set_fail_stop_status(ZX_OK);
      env.dci().set_fail_disconnect_status(ZX_OK);
      env.dci().fail_cancel_all_status_.store(ZX_ERR_NOT_SUPPORTED);
    });
  });

  auto periph_client = Client();
  auto clear_res = periph_client->ClearFunctions();
  ASSERT_TRUE(clear_res.ok()) << clear_res.FormatDescription();
  ExpectState(UsbPeripheral::DeviceState::kNoConfiguration);

  dut().RunInDriverContext([](UsbPeripheral& peripheral) {
    auto hierarchy = usb_inspect::ReadHierarchyFromInspector(peripheral.inspector());
    auto* periph_state = hierarchy.GetByPath({"usb-peripheral", "peripheral_state"});
    ASSERT_NE(periph_state, nullptr);
    EXPECT_THAT(*periph_state,
                NodeMatches(PropertyList(Contains(BoolIs("clear_in_progress", false)))));
  });

  // Reset DCI error injection and verify a subsequent SetConfiguration + ClearFunctions cycle
  // succeeds and stops the controller cleanly.
  reset_errors.call();
  fidl::Arena arena;
  auto set_res = periph_client->SetConfiguration(CreateTestDeviceDescriptor(),
                                                 CreateTestFunctionDescriptors(arena));
  ASSERT_TRUE(set_res.ok()) << set_res.FormatDescription();
  ASSERT_TRUE(set_res->is_ok());
  WaitForChildNode("function-000");

  auto clear_res2 = periph_client->ClearFunctions();
  ASSERT_TRUE(clear_res2.ok()) << clear_res2.FormatDescription();
  ExpectState(UsbPeripheral::DeviceState::kNoConfiguration);
  ExpectControllerStarted(false);
}

// Verifies that closing the DCI channel (ZX_ERR_PEER_CLOSED) while StopController() is in flight
// during ClearFunctions() still completes teardown cleanly without wedging clear_in_progress_ or
// stop_in_progress_.
TEST_F(UnmanagedUsbPeripheralReadyTest,
       ClearFunctionsCompletesWhenDciChannelClosesDuringStopController) {
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  StartDriverWithConfig(config);

  auto function_clients_res = TransitionToPeripheralReady();
  ASSERT_OK(function_clients_res);

  std::mutex stop_lock;
  std::optional<FakeDevice::StopControllerCompleterAsync> held_stop;
  auto stop_cleanup = fit::defer([&] {
    std::optional<FakeDevice::StopControllerCompleterAsync> to_close;
    {
      std::lock_guard lock(stop_lock);
      to_close = std::move(held_stop);
      held_stop.reset();
    }
    dut().RunInEnvironmentTypeContext(
        [to_close = std::move(to_close)](UsbPeripheralTestEnvironment& env) mutable {
          env.dci().set_on_stop_controller_async(nullptr);
          if (to_close.has_value()) {
            to_close->Close(ZX_ERR_PEER_CLOSED);
          }
        });
  });
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().set_on_stop_controller_async([&](FakeDevice::StopControllerCompleterAsync completer) {
      std::lock_guard lock(stop_lock);
      held_stop.emplace(std::move(completer));
    });
  });

  auto periph_client_res = ConnectPeripheral();
  ASSERT_OK(periph_client_res);
  fidl::WireSharedClient<fperipheral::Device> periph_async(
      periph_client_res.value().TakeClientEnd(), fdf::Dispatcher::GetCurrent()->async_dispatcher());
  bool clear_completed = false;
  periph_async->ClearFunctions().ThenExactlyOnce(
      [&](fidl::WireUnownedResult<fperipheral::Device::ClearFunctions>& res) {
        ASSERT_TRUE(res.ok()) << res.FormatDescription();
        clear_completed = true;
      });

  dut().runtime().RunUntil([&] {
    std::lock_guard lock(stop_lock);
    return held_stop.has_value();
  });
  ExpectState(UsbPeripheral::DeviceState::kClearingFunctions);
  EXPECT_FALSE(clear_completed);

  {
    std::optional<FakeDevice::StopControllerCompleterAsync> to_close;
    {
      std::lock_guard lock(stop_lock);
      to_close = std::move(held_stop);
      held_stop.reset();
    }
    ASSERT_TRUE(to_close.has_value());
    dut().RunInEnvironmentTypeContext(
        [to_close = std::move(to_close)](UsbPeripheralTestEnvironment& env) mutable {
          env.dci().set_on_stop_controller_async(nullptr);
          env.dci().set_controller_started(false);
          to_close->Close(ZX_ERR_PEER_CLOSED);
        });
  }

  dut().runtime().RunUntil([&] { return clear_completed; });
  ExpectState(UsbPeripheral::DeviceState::kNoConfiguration);
  dut().RunInDriverContext([](UsbPeripheral& peripheral) {
    auto hierarchy = usb_inspect::ReadHierarchyFromInspector(peripheral.inspector());
    auto* periph_state = hierarchy.GetByPath({"usb-peripheral", "peripheral_state"});
    ASSERT_NE(periph_state, nullptr);
    EXPECT_THAT(*periph_state,
                NodeMatches(PropertyList(Contains(BoolIs("clear_in_progress", false)))));
  });
}

// Verifies that driver Stop() and destruction complete cleanly even when an async DCI
// EndpointSetStall() call from a control transfer is still in flight and teardown
// StopController()/CancelAll() calls return domain ZX_ERR_CANCELED.
TEST_F(UsbPeripheralReadyTest, DriverShutdownCompletesWithInFlightDciSetStallAndCanceledTeardown) {
  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  fdescriptor::wire::UsbSetup set_config = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 0,
  };
  auto set_res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(set_res.ok()) << set_res.FormatDescription();
  ASSERT_TRUE(set_res->is_ok());

  uint8_t ep_addr = 0;
  dut().RunInDriverContext([&](UsbPeripheral& driver) {
    auto alloc = driver.GetResourceAllocations(0);
    ASSERT_FALSE(alloc.endpoint_addrs.empty());
    ep_addr = alloc.endpoint_addrs[0];
  });

  std::mutex stall_lock;
  std::optional<FakeDevice::EndpointSetStallCompleterAsync> held_set_stall;
  auto cleanup = fit::defer([&] {
    dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
      env.dci().set_on_endpoint_set_stall_async(nullptr);
      env.dci().set_on_cancel_all_async(nullptr);
      env.dci().set_fail_disconnect_status(ZX_OK);
      env.dci().set_fail_stop_status(ZX_OK);
    });
    std::optional<FakeDevice::EndpointSetStallCompleterAsync> to_reply;
    {
      std::lock_guard lock(stall_lock);
      to_reply = std::move(held_set_stall);
      held_set_stall.reset();
    }
    if (to_reply.has_value()) {
      to_reply->ReplySuccess();
    }
  });
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().set_on_endpoint_set_stall_async(
        [&](uint8_t, FakeDevice::EndpointSetStallCompleterAsync completer) {
          std::lock_guard lock(stall_lock);
          held_set_stall.emplace(std::move(completer));
        });
    env.dci().set_fail_disconnect_status(ZX_ERR_NOT_SUPPORTED);
    env.dci().set_on_cancel_all_async([](uint8_t, FakeDevice::CancelAllCompleterAsync completer) {
      completer.ReplyError(ZX_ERR_CANCELED);
    });
  });

  fdescriptor::wire::UsbSetup set_feature = {
      .bm_request_type = static_cast<uint8_t>(fdescriptor::EndpointDirection::kOut |
                                              fdescriptor::RequestRecipient::kEndpoint |
                                              fdescriptor::RequestType::kStandard),
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetFeature),
      .w_value = fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt),
      .w_index = ep_addr,
      .w_length = 0,
  };
  auto set_feature_future = std::async(std::launch::async, [&] {
    auto res = dci()->Control(set_feature, fidl::VectorView<uint8_t>());
    if (res.ok()) {
      EXPECT_TRUE(res->is_error());
      if (res->is_error()) {
        EXPECT_STATUS(res->error_value(), ZX_ERR_CANCELED);
      }
    }
  });

  dut().runtime().RunUntil([&] {
    std::lock_guard lock(stall_lock);
    return held_set_stall.has_value();
  });

  // Make teardown StopController() return domain ZX_ERR_CANCELED as well, then stop and destroy
  // the driver while held_set_stall is still pending.
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().set_fail_stop_status(ZX_ERR_CANCELED); });
  ASSERT_OK(StopAndDestroyDriverForTesting());

  set_feature_future.get();
  cleanup.call();
}

// Fixture hosting UsbPeripheral on the live foreground dispatcher so tests can destroy
// UsbPeripheral mid-RPC while the foreground dispatcher is still running (before ~dci_()'s
// async TeardownTask executes).
class UsbPeripheralLiveDestroyTest : public ::testing::Test {
 public:
  void SetUp() override {
    env_dispatcher_ = runtime_.StartBackgroundDispatcher();
    env_wrapper_.emplace(env_dispatcher_->async_dispatcher(), std::in_place);
    env_wrapper_->SyncCall([](auto* env) { env->user_env().Init("Test serial number"); });
  }

  void TearDown() override {
    dut_.reset();
    runtime_.RunUntilIdle();
    env_wrapper_.reset();
  }

 protected:
  void StartDriver(std::vector<std::string> functions) {
    auto start_args = env_wrapper_->SyncCall(
        &fdf_testing::internal::EnvWrapper<UsbPeripheralTestEnvironment>::Init);
    outgoing_client_ = env_wrapper_->SyncCall(
        &fdf_testing::internal::EnvWrapper<UsbPeripheralTestEnvironment>::TakeOutgoingClient);
    usb_peripheral_config::Config config;
    config.functions() = std::move(functions);
    start_args.config().emplace(config.ToVmo());

    dut_.emplace();
    ASSERT_OK(runtime_.RunToCompletion(dut_->Start(std::move(start_args))));
  }

  template <typename ServiceMember>
  zx::result<fidl::ClientEnd<typename ServiceMember::ProtocolType>> Connect(
      std::string_view instance = component::kDefaultInstance) {
    auto [svc_client, svc_server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
    zx_status_t status = fdio_open3_at(
        outgoing_client_.handle()->get(), "/svc",
        uint64_t{fuchsia_io::wire::kPermReadable | fuchsia_io::wire::Flags::kProtocolDirectory},
        svc_server.TakeChannel().release());
    if (status != ZX_OK) {
      return zx::error(status);
    }
    return component::ConnectAtMember<ServiceMember>(svc_client, instance);
  }

  void ConfigureFunction(fidl::WireSyncClient<ffunction::UsbFunction>& fn_client,
                         std::shared_ptr<FakeUsbFunction>& out_fake) {
    auto fake_ep = fidl::CreateEndpoints<ffunction::UsbFunctionInterface>();
    ASSERT_OK(fake_ep);
    out_fake = std::make_shared<FakeUsbFunction>();
    out_fake->Bind(runtime_.StartBackgroundDispatcher(), std::move(fake_ep->server));

    runtime_.PerformBlockingWork([&] {
      fidl::Arena arena;
      ffunction::wire::EndpointResource endpoints[2];
      auto ep_ends1 = fidl::CreateEndpoints<fendpoint::Endpoint>();
      ASSERT_OK(ep_ends1);
      endpoints[0].direction = fdescriptor::wire::EndpointDirection::kOut;
      endpoints[0].ep_info = BulkEpInfo(arena);
      endpoints[0].max_packet_size = 512;
      endpoints[0].endpoint = std::move(ep_ends1->server);

      auto ep_ends2 = fidl::CreateEndpoints<fendpoint::Endpoint>();
      ASSERT_OK(ep_ends2);
      endpoints[1].direction = fdescriptor::wire::EndpointDirection::kIn;
      endpoints[1].ep_info = BulkEpInfo(arena);
      endpoints[1].max_packet_size = 512;
      endpoints[1].endpoint = std::move(ep_ends2->server);

      fidl::WireResult alloc_res = fn_client->AllocResources(
          1, fidl::VectorView<ffunction::wire::EndpointResource>::FromExternal(endpoints, 2), {});
      ASSERT_TRUE(alloc_res.ok()) << alloc_res.FormatDescription();
      ASSERT_TRUE(alloc_res->is_ok()) << zx_status_get_string(alloc_res->error_value());

      const uint8_t intf = alloc_res->value()->interface_nums[0];
      const uint8_t ep_out = alloc_res->value()->endpoint_addrs[0];
      const uint8_t ep_in = alloc_res->value()->endpoint_addrs[1];
      std::vector<uint8_t> descriptors = {
          0x09, 0x04, intf,   0x00, 0x02, 0xFF, 0x00, 0x00, 0x00,  // Interface
          0x07, 0x05, ep_out, 0x02, 0x40, 0x00, 0x00,              // Bulk Out
          0x07, 0x05, ep_in,  0x02, 0x40, 0x00, 0x00,              // Bulk In
      };

      fidl::WireResult conf_res = fn_client->Configure(
          fidl::VectorView<uint8_t>::FromExternal(descriptors), std::move(fake_ep->client));
      ASSERT_TRUE(conf_res.ok()) << conf_res.FormatDescription();
      ASSERT_TRUE(conf_res->is_ok()) << zx_status_get_string(conf_res->error_value());
    });
  }

  uint64_t GetUnconfigureAllCount() {
    auto hierarchy = usb_inspect::ReadHierarchyFromInspector((**dut_)->inspector());
    const auto* periph_state = hierarchy.GetByPath({"usb-peripheral", "peripheral_state"});
    if (periph_state == nullptr) {
      return 0;
    }
    const auto* prop =
        periph_state->node().get_property<inspect::UintPropertyValue>("unconfigure_all_count");
    return prop != nullptr ? prop->value() : 0;
  }

  bool IsFunctionRegistered(std::string_view name) {
    auto hierarchy = usb_inspect::ReadHierarchyFromInspector((**dut_)->inspector());
    const auto* fn_node = hierarchy.GetByPath({"usb-peripheral", "functions", std::string(name)});
    if (fn_node == nullptr) {
      return false;
    }
    const auto* prop = fn_node->node().get_property<inspect::BoolPropertyValue>("registered");
    return prop != nullptr && prop->value();
  }

  void DrainForegroundDispatcher() {
    bool drained = false;
    ASSERT_OK(async::PostTask(runtime_.GetForegroundDispatcher()->async_dispatcher(),
                              [&] { drained = true; }));
    runtime_.RunUntil([&] { return drained; }, zx::duration::infinite());
    runtime_.RunUntilIdle();
  }

  fdf_testing::DriverRuntime runtime_;
  fdf::UnownedSynchronizedDispatcher env_dispatcher_;
  std::optional<async_patterns::TestDispatcherBound<
      fdf_testing::internal::EnvWrapper<UsbPeripheralTestEnvironment>>>
      env_wrapper_;
  fidl::ClientEnd<fuchsia_io::Directory> outgoing_client_;
  std::optional<fdf_testing::internal::DriverUnderTest<UsbPeripheral>> dut_;
};

// Regression test for member destruction order and weak_ptr capture in CompleteFunctionsTeardown():
// destroying UsbPeripheral on a live dispatcher while ClearFunctions()'s dci_->StopController()
// .Then() ResponseContext is still pending must synchronously destroy UsbFunction (closing its
// bindings_) inside ~UsbPeripheral() BEFORE ~dci_()'s async TeardownTask runs, so closing the
// UsbFunction client channel and draining TeardownTask cannot hit a dangling peripheral_.
TEST_F(UsbPeripheralLiveDestroyTest,
       DestroyWhileClearFunctionsDciStopPendingAndFunctionChannelCloses) {
  StartDriver({"test"});

  auto fn_ep = Connect<ffunction::UsbFunctionService::Device>("function-000");
  ASSERT_OK(fn_ep);
  fidl::WireSyncClient<ffunction::UsbFunction> fn_client(std::move(fn_ep.value()));
  std::shared_ptr<FakeUsbFunction> fake_fn;
  ConfigureFunction(fn_client, fake_fn);
  EXPECT_EQ((**dut_)->SnapshotState(), UsbPeripheral::DeviceState::kPeripheralReady);

  std::mutex stop_lock;
  std::optional<FakeDevice::StopControllerCompleterAsync> held_stop;
  auto stop_cleanup = fit::defer([&] {
    env_wrapper_->SyncCall(
        [](auto* env) { env->user_env().dci().set_on_stop_controller_async(nullptr); });
    std::optional<FakeDevice::StopControllerCompleterAsync> to_reply;
    {
      std::lock_guard lock(stop_lock);
      to_reply = std::move(held_stop);
      held_stop.reset();
    }
    if (to_reply.has_value()) {
      to_reply->ReplySuccess();
    }
  });
  env_wrapper_->SyncCall([&](auto* env) {
    env->user_env().dci().set_on_stop_controller_async(
        [&](FakeDevice::StopControllerCompleterAsync completer) {
          {
            std::lock_guard lock(stop_lock);
            held_stop.emplace(std::move(completer));
          }
          runtime_.Quit();
        });
  });

  auto periph_ep = Connect<fperipheral::Service::Device>();
  ASSERT_OK(periph_ep);
  fidl::WireSyncClient<fperipheral::Device> periph_sync(std::move(periph_ep.value()));
  std::atomic<bool> clear_done{false};
  auto clear_future = std::async(std::launch::async, [&] {
    auto res = periph_sync->ClearFunctions();
    EXPECT_FALSE(res.ok());
    clear_done.store(true);
  });

  while (true) {
    {
      std::lock_guard lock(stop_lock);
      if (held_stop.has_value()) {
        break;
      }
    }
    runtime_.Run();
    runtime_.ResetQuit();
  }
  runtime_.ResetQuit();
  EXPECT_EQ((**dut_)->SnapshotState(), UsbPeripheral::DeviceState::kClearingFunctions);
  EXPECT_FALSE(clear_done.load());

  // Destroy UsbPeripheral on the live foreground dispatcher while dci_->StopController() is still
  // pending (before ~dci_()'s async TeardownTask has executed).
  dut_.reset();

  // Synchronously close the UsbFunction client channel immediately after ~UsbPeripheral() (before
  // ~dci_()'s TeardownTask runs). If CompleteFunctionsTeardown() had captured
  // shared_ptr<UsbFunction> in dci_'s ResponseContext, UsbFunction would still be alive with open
  // bindings_ and closing fn_client would trigger empty_set_handler against dangling peripheral_
  // when the dispatcher drains.
  fn_client = {};
  stop_cleanup.call();
  DrainForegroundDispatcher();

  clear_future.get();
  EXPECT_TRUE(clear_done.load());
  ASSERT_OK(fake_fn->WaitUntilUnbound(zx::duration::infinite()));
}

// Regression test verifying that destroying UsbPeripheral while StopController() is pending AND
// overlapping Deconfigure() / ClearFunctions() callbacks (including a DeconfigureCompleter::Async)
// are queued in pending_stop_callbacks_ closes all UsbFunction::bindings_ in ~functions_() BEFORE
// destroying pending_stop_callbacks_, avoiding AbandonedAsyncReply / empty_set_handler UAFs.
TEST_F(UsbPeripheralLiveDestroyTest,
       DestroyWhileOverlappingDeconfigureQueuedInPendingStopCallbacks) {
  StartDriver({"test", "cdc"});

  auto fn0_ep = Connect<ffunction::UsbFunctionService::Device>("function-000");
  ASSERT_OK(fn0_ep);
  fidl::WireSyncClient<ffunction::UsbFunction> fn0_sync(std::move(fn0_ep.value()));
  std::shared_ptr<FakeUsbFunction> fake_fn0;
  ConfigureFunction(fn0_sync, fake_fn0);

  auto fn1_ep = Connect<ffunction::UsbFunctionService::Device>("function-001");
  ASSERT_OK(fn1_ep);
  fidl::WireSyncClient<ffunction::UsbFunction> fn1_sync(std::move(fn1_ep.value()));
  std::shared_ptr<FakeUsbFunction> fake_fn1;
  ConfigureFunction(fn1_sync, fake_fn1);
  EXPECT_EQ((**dut_)->SnapshotState(), UsbPeripheral::DeviceState::kPeripheralReady);

  std::mutex stop_lock;
  std::optional<FakeDevice::StopControllerCompleterAsync> held_stop;
  std::atomic<uint32_t> stop_controller_calls{0};
  auto stop_cleanup = fit::defer([&] {
    env_wrapper_->SyncCall(
        [](auto* env) { env->user_env().dci().set_on_stop_controller_async(nullptr); });
    std::optional<FakeDevice::StopControllerCompleterAsync> to_reply;
    {
      std::lock_guard lock(stop_lock);
      to_reply = std::move(held_stop);
      held_stop.reset();
    }
    if (to_reply.has_value()) {
      to_reply->ReplySuccess();
    }
  });
  env_wrapper_->SyncCall([&](auto* env) {
    env->user_env().dci().set_on_stop_controller_async(
        [&](FakeDevice::StopControllerCompleterAsync completer) {
          stop_controller_calls.fetch_add(1);
          {
            std::lock_guard lock(stop_lock);
            held_stop.emplace(std::move(completer));
          }
          runtime_.Quit();
        });
  });

  fidl::WireSharedClient<ffunction::UsbFunction> fn0_async(
      fn0_sync.TakeClientEnd(), runtime_.GetForegroundDispatcher()->async_dispatcher());
  fidl::WireSharedClient<ffunction::UsbFunction> fn1_async(
      fn1_sync.TakeClientEnd(), runtime_.GetForegroundDispatcher()->async_dispatcher());

  // 1. fn0->Deconfigure() triggers dci_->StopController() (held open, with fn0's
  //    DeconfigureCompleter::Async captured inside dci_'s ResponseContext).
  bool deconf0_done = false;
  fn0_async->Deconfigure().ThenExactlyOnce(
      [&](fidl::WireUnownedResult<ffunction::UsbFunction::Deconfigure>& res) {
        EXPECT_FALSE(res.ok());
        deconf0_done = true;
      });
  while (true) {
    {
      std::lock_guard lock(stop_lock);
      if (held_stop.has_value()) {
        break;
      }
    }
    runtime_.Run();
    runtime_.ResetQuit();
  }
  runtime_.ResetQuit();
  EXPECT_EQ(stop_controller_calls.load(), 1u);
  EXPECT_EQ((**dut_)->SnapshotState(), UsbPeripheral::DeviceState::kUnregisteringFunction);

  // 2. Overlapping fn1->Deconfigure() queues fn1's DeconfigureCompleter::Async onto
  //    pending_stop_callbacks_.
  bool deconf1_done = false;
  fn1_async->Deconfigure().ThenExactlyOnce(
      [&](fidl::WireUnownedResult<ffunction::UsbFunction::Deconfigure>& res) {
        EXPECT_FALSE(res.ok());
        deconf1_done = true;
      });
  runtime_.RunUntil([&] { return !IsFunctionRegistered("function-001"); },
                    zx::duration::infinite());
  EXPECT_EQ(stop_controller_calls.load(), 1u);

  // 3. Overlapping ClearFunctions() also queues CompleteFunctionsTeardown() (capturing weak_ptr
  //    to_teardown) onto pending_stop_callbacks_.
  auto periph_ep = Connect<fperipheral::Service::Device>();
  ASSERT_OK(periph_ep);
  fidl::WireSyncClient<fperipheral::Device> periph_sync(std::move(periph_ep.value()));
  std::atomic<bool> clear_done{false};
  auto clear_future = std::async(std::launch::async, [&] {
    auto res = periph_sync->ClearFunctions();
    EXPECT_FALSE(res.ok());
    clear_done.store(true);
  });
  runtime_.RunUntil([&] { return GetUnconfigureAllCount() >= 2; }, zx::duration::infinite());
  EXPECT_EQ(stop_controller_calls.load(), 1u);
  EXPECT_EQ((**dut_)->SnapshotState(), UsbPeripheral::DeviceState::kClearingFunctions);
  EXPECT_FALSE(deconf0_done);
  EXPECT_FALSE(deconf1_done);
  EXPECT_FALSE(clear_done.load());

  // Destroy UsbPeripheral on the live foreground dispatcher while StopController() is pending and
  // pending_stop_callbacks_ holds both fn1's DeconfigureCompleter::Async and ClearFunctions'
  // CompleteFunctionsTeardown callback.
  dut_.reset();

  // Close both UsbFunction client channels, resolve held_stop, and drain the foreground dispatcher
  // twice so both client-side channel teardown and ~dci_()'s TeardownTask (plus any resulting
  // server-side handler if UsbFunction had survived) execute cleanly.
  fn0_async = {};
  fn1_async = {};
  stop_cleanup.call();
  DrainForegroundDispatcher();
  DrainForegroundDispatcher();

  clear_future.get();
  EXPECT_TRUE(clear_done.load());
  ASSERT_OK(fake_fn0->WaitUntilUnbound(zx::duration::infinite()));
  ASSERT_OK(fake_fn1->WaitUntilUnbound(zx::duration::infinite()));
}

// Verifies that Start() fails cleanly and stops UsbDciInterfaceServer when dci_->SetInterface()
// returns an error.
TEST_F(UnmanagedUsbPeripheralTest, StartFailsCleanlyOnSetInterfaceError) {
  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    env.dci().set_fail_set_interface_status(ZX_ERR_IO);
  });

  auto start_res = dut().StartDriverWithCustomStartArgs([](auto& start_args) {
    start_args.config().emplace(usb_peripheral_config::Config{}.ToVmo());
  });
  EXPECT_STATUS(start_res, ZX_ERR_IO);

  auto dci_client = dut().RunInEnvironmentTypeContext<fidl::ClientEnd<fdci::UsbDciInterface>>(
      [](auto& env) { return env.TakeDciClient(); });
  zx_signals_t observed = 0;
  EXPECT_OK(dci_client.channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(), &observed));
  EXPECT_TRUE(observed & ZX_CHANNEL_PEER_CLOSED);
}

// Verifies that Start() fails cleanly and stops UsbDciInterfaceServer when dci_->GetHardwareInfo()
// returns a non-ZX_ERR_NOT_SUPPORTED error.
TEST_F(UnmanagedUsbPeripheralTest, StartFailsCleanlyOnGetHardwareInfoError) {
  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    env.dci().set_fail_get_hardware_info_status(ZX_ERR_IO);
  });

  auto start_res = dut().StartDriverWithCustomStartArgs([](auto& start_args) {
    start_args.config().emplace(usb_peripheral_config::Config{}.ToVmo());
  });
  EXPECT_STATUS(start_res, ZX_ERR_IO);

  auto dci_client = dut().RunInEnvironmentTypeContext<fidl::ClientEnd<fdci::UsbDciInterface>>(
      [](auto& env) { return env.TakeDciClient(); });
  zx_signals_t observed = 0;
  EXPECT_OK(dci_client.channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(), &observed));
  EXPECT_TRUE(observed & ZX_CHANNEL_PEER_CLOSED);
}

// Verifies that CommonControl SET_FEATURE(ENDPOINT_HALT) calls EndpointSetStall directly without
// CancelAll, and that a SetConnected(false) racing while async EndpointSetStall is in flight
// prevents the stale completion from polluting stalled_eps_.
TEST_F(UsbPeripheralReadyTest,
       SetFeatureEndpointHaltDoesNotRetainStallOnDisconnectDuringAsyncSetStall) {
  ASSERT_OK(dci()->SetConnected(true).status());
  ExpectState(UsbPeripheral::DeviceState::kHostConnected);

  fdescriptor::wire::UsbSetup set_config = {
      .bm_request_type = fdescriptor::kStandardDeviceRequestOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
      .w_value = 1,
      .w_index = 0,
      .w_length = 0,
  };
  auto set_res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(set_res.ok()) << set_res.FormatDescription();
  ASSERT_TRUE(set_res->is_ok());

  uint8_t ep_addr = 0;
  dut().RunInDriverContext([&](UsbPeripheral& driver) {
    auto alloc = driver.GetResourceAllocations(0);
    ASSERT_FALSE(alloc.endpoint_addrs.empty());
    ep_addr = alloc.endpoint_addrs[0];
  });

  std::mutex stall_lock;
  std::optional<FakeDevice::EndpointSetStallCompleterAsync> held_set_stall;
  uint8_t stalled_ep_addr = 0;
  auto stall_cleanup = fit::defer([&] {
    dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
      env.dci().set_on_endpoint_set_stall_async(nullptr);
    });
    std::optional<FakeDevice::EndpointSetStallCompleterAsync> to_reply;
    {
      std::lock_guard lock(stall_lock);
      to_reply = std::move(held_set_stall);
      held_set_stall.reset();
    }
    if (to_reply.has_value()) {
      to_reply->ReplySuccess();
    }
  });
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.dci().clear_cancelled_endpoints();
    env.dci().set_on_endpoint_set_stall_async(
        [&](uint8_t addr, FakeDevice::EndpointSetStallCompleterAsync completer) {
          std::lock_guard lock(stall_lock);
          stalled_ep_addr = addr;
          held_set_stall.emplace(std::move(completer));
        });
  });

  fdescriptor::wire::UsbSetup set_feature = {
      .bm_request_type = static_cast<uint8_t>(fdescriptor::EndpointDirection::kOut |
                                              fdescriptor::RequestRecipient::kEndpoint |
                                              fdescriptor::RequestType::kStandard),
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetFeature),
      .w_value = fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt),
      .w_index = ep_addr,
      .w_length = 0,
  };
  std::atomic<bool> set_feature_finished{false};
  auto set_feature_future = std::async(std::launch::async, [&] {
    auto res = dci()->Control(set_feature, fidl::VectorView<uint8_t>());
    EXPECT_TRUE(res.ok()) << res.FormatDescription();
    set_feature_finished.store(true);
  });

  dut().runtime().RunUntil([&] {
    std::lock_guard lock(stall_lock);
    return held_set_stall.has_value();
  });
  EXPECT_EQ(stalled_ep_addr, ep_addr);
  EXPECT_FALSE(set_feature_finished.load());
  dut().RunInEnvironmentTypeContext([](UsbPeripheralTestEnvironment& env) {
    EXPECT_TRUE(env.dci().cancelled_endpoints().empty());
  });

  // Disconnect clears tracked stalls and advances ep_stall_clear_seq_ while EndpointSetStall is
  // still in flight.
  ASSERT_OK(dci()->SetConnected(false).status());
  ExpectState(UsbPeripheral::DeviceState::kPeripheralReady);
  EXPECT_FALSE(set_feature_finished.load());

  stall_cleanup.call();
  dut().runtime().RunUntil([&] { return set_feature_finished.load(); });
  set_feature_future.get();

  // Reconnect and verify the stale EndpointSetStall completion did not re-insert ep_addr into
  // stalled_eps_ (which would otherwise trigger a fallback EndpointClearStall during
  // SET_CONFIGURATION(1)).
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.dci().clear_clear_stalls(); });
  ASSERT_OK(dci()->SetConnected(true).status());
  auto reconfig_res = dci()->Control(set_config, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(reconfig_res.ok()) << reconfig_res.FormatDescription();
  ASSERT_TRUE(reconfig_res->is_ok());
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { EXPECT_TRUE(env.dci().clear_stalls().empty()); });

  fdescriptor::wire::UsbSetup get_status = {
      .bm_request_type = static_cast<uint8_t>(fdescriptor::EndpointDirection::kIn |
                                              fdescriptor::RequestRecipient::kEndpoint |
                                              fdescriptor::RequestType::kStandard),
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus),
      .w_value = 0,
      .w_index = ep_addr,
      .w_length = 2,
  };
  auto status_res = dci()->Control(get_status, fidl::VectorView<uint8_t>());
  ASSERT_TRUE(status_res.ok()) << status_res.FormatDescription();
  ASSERT_TRUE(status_res->is_ok());
  ASSERT_EQ(status_res->value()->read.size(), 2u);
  uint16_t status_word = static_cast<uint16_t>(
      status_res->value()->read[0] | (static_cast<uint16_t>(status_res->value()->read[1]) << 8));
  EXPECT_EQ(status_word, 0u);
}

// Verifies that when SerialNumberMetadata is absent and MacAddressMetadata is present,
// usb-peripheral asynchronously derives the USB serial descriptor from the MAC address and
// forwards only MacAddressMetadata to child functions.
TEST_F(UnmanagedUsbPeripheralTest, MacAddressMetadataFallbackAndForwarding) {
  constexpr std::array<uint8_t, 6> kMac = {0x01, 0x02, 0x03, 0x04, 0x05, 0x06};
  dut().RunInEnvironmentTypeContext([&](UsbPeripheralTestEnvironment& env) {
    env.ClearSerialNumber();
    env.SetMacAddress(kMac);
  });

  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  ASSERT_NO_FATAL_FAILURE(StartDriverWithConfig(config));
  WaitForChildNode("function-000");

  ASSERT_NO_FATAL_FAILURE(ExpectUsbSerialDescriptor(dci(), "010203040506"));

  auto svc_dir = dut().ConnectToDriverSvcDir();
  zx::result<std::optional<fuchsia_boot_metadata::MacAddressMetadata>> mac_result =
      fdf_metadata::GetMetadataIfExists<fuchsia_boot_metadata::MacAddressMetadata>(svc_dir,
                                                                                   "function-000");
  ASSERT_OK(mac_result);
  ASSERT_TRUE(mac_result.value().has_value());
  ASSERT_TRUE(mac_result.value()->mac_address().has_value());
  EXPECT_EQ(mac_result.value()->mac_address()->octets(), kMac);

  zx::result<std::optional<fuchsia_boot_metadata::SerialNumberMetadata>> serial_result =
      fdf_metadata::GetMetadataIfExists<fuchsia_boot_metadata::SerialNumberMetadata>(
          svc_dir, "function-000");
  ASSERT_OK(serial_result);
  EXPECT_FALSE(serial_result.value().has_value());
}

// Verifies that when both SerialNumberMetadata and MacAddressMetadata are present,
// usb-peripheral prefers SerialNumberMetadata for the USB serial descriptor and forwards both
// metadata types to child functions.
TEST_F(UnmanagedUsbPeripheralTest, ForwardsBothSerialNumberAndMacAddressMetadata) {
  constexpr std::array<uint8_t, 6> kMac = {0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF};
  dut().RunInEnvironmentTypeContext(
      [&](UsbPeripheralTestEnvironment& env) { env.SetMacAddress(kMac); });

  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  ASSERT_NO_FATAL_FAILURE(StartDriverWithConfig(config));
  WaitForChildNode("function-000");

  ASSERT_NO_FATAL_FAILURE(ExpectUsbSerialDescriptor(dci(), kSerialNumber));

  auto svc_dir = dut().ConnectToDriverSvcDir();
  zx::result<std::optional<fuchsia_boot_metadata::SerialNumberMetadata>> serial_result =
      fdf_metadata::GetMetadataIfExists<fuchsia_boot_metadata::SerialNumberMetadata>(
          svc_dir, "function-000");
  ASSERT_OK(serial_result);
  ASSERT_TRUE(serial_result.value().has_value());
  ASSERT_TRUE(serial_result.value()->serial_number().has_value());
  EXPECT_EQ(serial_result.value()->serial_number().value(), kSerialNumber);

  zx::result<std::optional<fuchsia_boot_metadata::MacAddressMetadata>> mac_result =
      fdf_metadata::GetMetadataIfExists<fuchsia_boot_metadata::MacAddressMetadata>(svc_dir,
                                                                                   "function-000");
  ASSERT_OK(mac_result);
  ASSERT_TRUE(mac_result.value().has_value());
  ASSERT_TRUE(mac_result.value()->mac_address().has_value());
  EXPECT_EQ(mac_result.value()->mac_address()->octets(), kMac);
}

// Verifies that when neither SerialNumberMetadata nor MacAddressMetadata is available,
// usb-peripheral falls back to the default serial number string descriptor.
TEST_F(UnmanagedUsbPeripheralTest, DefaultSerialNumberFallbackWhenNoBootMetadata) {
  dut().RunInEnvironmentTypeContext(
      [](UsbPeripheralTestEnvironment& env) { env.ClearSerialNumber(); });

  ASSERT_NO_FATAL_FAILURE(StartDriverWithConfig(usb_peripheral_config::Config{}));

  ASSERT_NO_FATAL_FAILURE(ExpectUsbSerialDescriptor(dci(), "0123456789ABCDEF"));
}

class FakeBlockingNodeController
    : public fidl::WireServer<fuchsia_driver_framework::NodeController> {
 public:
  void Bind(async_dispatcher_t* dispatcher,
            fidl::ServerEnd<fuchsia_driver_framework::NodeController> server_end,
            fit::callback<void()> on_remove = nullptr) {
    on_remove_ = std::move(on_remove);
    binding_.emplace(dispatcher, std::move(server_end), this, fidl::kIgnoreBindingClosure);
  }

  void Close() { binding_.reset(); }
  bool remove_called() const { return remove_called_; }

  void Remove(RemoveCompleter::Sync& completer) override {
    remove_called_ = true;
    if (on_remove_) {
      auto cb = std::move(on_remove_);
      cb();
    }
  }
  void RequestBind(RequestBindRequestView request, RequestBindCompleter::Sync& completer) override {
    completer.ReplyError(ZX_ERR_NOT_SUPPORTED);
  }
  void WaitForDriver(WaitForDriverCompleter::Sync& completer) override {
    completer.ReplyError(ZX_ERR_NOT_SUPPORTED);
  }
  void handle_unknown_method(
      fidl::UnknownMethodMetadata<fuchsia_driver_framework::NodeController> metadata,
      fidl::UnknownMethodCompleter::Sync& completer) override {}

 private:
  bool remove_called_ = false;
  fit::callback<void()> on_remove_;
  std::optional<fidl::ServerBinding<fuchsia_driver_framework::NodeController>> binding_;
};

class FakeBlockingNode : public fidl::WireServer<fuchsia_driver_framework::Node> {
 public:
  explicit FakeBlockingNode(async_dispatcher_t* dispatcher) : dispatcher_(dispatcher) {}

  fidl::ClientEnd<fuchsia_driver_framework::Node> CreateClient() {
    auto [client, server] = fidl::Endpoints<fuchsia_driver_framework::Node>::Create();
    bindings_.AddBinding(dispatcher_, std::move(server), this, fidl::kIgnoreBindingClosure);
    return std::move(client);
  }

  void set_hold_function_add_child(bool hold) { hold_function_add_child_ = hold; }
  void set_fail_function_add_child(bool fail) { fail_function_add_child_ = fail; }
  void set_auto_close_on_remove(bool auto_close) { auto_close_on_remove_ = auto_close; }
  bool has_held_add_child() const { return held_add_child_.has_value(); }
  FakeBlockingNodeController* function_controller() { return function_controller_.get(); }

  void ReplyHeldAddChild(fit::result<fuchsia_driver_framework::NodeError> result) {
    ASSERT_TRUE(held_add_child_.has_value());
    auto completer = std::move(*held_add_child_);
    held_add_child_.reset();
    if (result.is_ok()) {
      completer.ReplySuccess();
    } else {
      completer.ReplyError(result.error_value());
    }
  }

  void AddChild(AddChildRequestView request, AddChildCompleter::Sync& completer) override {
    std::string_view name = request->args.has_name() ? request->args.name().get() : "";
    if (request->node.is_valid()) {
      // Owned child ("usb-peripheral"): bind controller and node on the same dispatcher.
      owned_controller_ = std::make_unique<FakeBlockingNodeController>();
      owned_controller_->Bind(dispatcher_, std::move(request->controller));
      bindings_.AddBinding(dispatcher_, std::move(request->node), this,
                           fidl::kIgnoreBindingClosure);
      completer.ReplySuccess();
      return;
    }

    if (fail_function_add_child_) {
      completer.ReplyError(fuchsia_driver_framework::NodeError::kInternal);
      return;
    }

    function_controller_ = std::make_unique<FakeBlockingNodeController>();
    FakeBlockingNodeController* ctrl = function_controller_.get();
    fit::callback<void()> on_remove;
    if (auto_close_on_remove_) {
      on_remove = [ctrl]() { ctrl->Close(); };
    }
    function_controller_->Bind(dispatcher_, std::move(request->controller), std::move(on_remove));
    if (hold_function_add_child_ && name == "function-000") {
      held_add_child_.emplace(completer.ToAsync());
      return;
    }
    completer.ReplySuccess();
  }

  void ProvideResource(ProvideResourceRequestView request,
                       ProvideResourceCompleter::Sync& completer) override {
    completer.ReplyError(fuchsia_driver_framework::NodeError::kInternal);
  }

  void handle_unknown_method(fidl::UnknownMethodMetadata<fuchsia_driver_framework::Node> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer) override {}

 private:
  async_dispatcher_t* dispatcher_;
  bool hold_function_add_child_ = false;
  bool fail_function_add_child_ = false;
  bool auto_close_on_remove_ = false;
  fidl::ServerBindingGroup<fuchsia_driver_framework::Node> bindings_;
  std::unique_ptr<FakeBlockingNodeController> owned_controller_;
  std::unique_ptr<FakeBlockingNodeController> function_controller_;
  std::optional<AddChildCompleter::Async> held_add_child_;
};

template <typename FidlType>
class SameThreadMetadataServer : public fidl::WireServer<fuchsia_driver_metadata::Metadata> {
 public:
  explicit SameThreadMetadataServer(const FidlType& metadata) {
    fit::result persisted = fidl::Persist(metadata);
    ZX_ASSERT_MSG(persisted.is_ok(), "Failed to persist metadata");
    persisted_metadata_ = std::move(persisted.value());
  }

  explicit SameThreadMetadataServer(zx_status_t error) : error_(error) {}

  void Bind(async_dispatcher_t* dispatcher,
            fidl::ServerEnd<fuchsia_driver_metadata::Metadata> server_end) {
    bindings_.AddBinding(dispatcher, std::move(server_end), this, fidl::kIgnoreBindingClosure);
  }

  void GetPersistedMetadata(GetPersistedMetadataCompleter::Sync& completer) override {
    if (error_ != ZX_OK) {
      completer.ReplyError(error_);
      return;
    }
    completer.ReplySuccess(fidl::VectorView<uint8_t>::FromExternal(persisted_metadata_));
  }

 private:
  zx_status_t error_ = ZX_OK;
  std::vector<uint8_t> persisted_metadata_;
  fidl::ServerBindingGroup<fuchsia_driver_metadata::Metadata> bindings_;
};

class SameThreadPeersEnvironment : public fdf_testing::Environment {
 public:
  void Init(async_dispatcher_t* peer_dispatcher, FakeDevice* dci,
            SameThreadMetadataServer<fuchsia_boot_metadata::SerialNumberMetadata>* serial_srv,
            SameThreadMetadataServer<fuchsia_boot_metadata::MacAddressMetadata>* mac_srv) {
    peer_dispatcher_ = peer_dispatcher;
    dci_ = dci;
    serial_srv_ = serial_srv;
    mac_srv_ = mac_srv;
  }

  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    auto add_metadata = [&](const char* service_name, auto* server) -> zx::result<> {
      if (server == nullptr) {
        return zx::ok();
      }
      fuchsia_driver_metadata::Service::InstanceHandler handler(
          {.metadata = [dispatcher = peer_dispatcher_,
                        server](fidl::ServerEnd<fuchsia_driver_metadata::Metadata> server_end) {
            async::PostTask(dispatcher,
                            [dispatcher, server, server_end = std::move(server_end)]() mutable {
                              server->Bind(dispatcher, std::move(server_end));
                            });
          }});
      return to_driver_vfs.component().AddService(std::move(handler), service_name);
    };
    if (zx::result res = add_metadata(
            fuchsia_boot_metadata::SerialNumberMetadata::kSerializableName, serial_srv_);
        res.is_error()) {
      return res.take_error();
    }
    if (zx::result res =
            add_metadata(fuchsia_boot_metadata::MacAddressMetadata::kSerializableName, mac_srv_);
        res.is_error()) {
      return res.take_error();
    }
    fdci::UsbDciService::InstanceHandler dci_handler(
        {.device = [dispatcher = peer_dispatcher_,
                    dci = dci_](fidl::ServerEnd<fdci::UsbDci> server_end) {
          async::PostTask(dispatcher,
                          [dispatcher, dci, server_end = std::move(server_end)]() mutable {
                            dci->Bind(dispatcher, std::move(server_end));
                          });
        }});
    return to_driver_vfs.AddService<fdci::UsbDciService>(std::move(dci_handler));
  }

 private:
  async_dispatcher_t* peer_dispatcher_ = nullptr;
  FakeDevice* dci_ = nullptr;
  SameThreadMetadataServer<fuchsia_boot_metadata::SerialNumberMetadata>* serial_srv_ = nullptr;
  SameThreadMetadataServer<fuchsia_boot_metadata::MacAddressMetadata>* mac_srv_ = nullptr;
};

// Hosts UsbPeripheral and all of its FIDL peers (Node, SerialNumberMetadata, MacAddressMetadata,
// and FakeDevice UsbDci) on the same single foreground dispatcher thread. Only the incoming VFS
// runs on a background dispatcher for DriverBase2's fdio bootstrap; any synchronous FIDL call from
// UsbPeripheral during Start, metadata fetch, AddChild, ClearFunctions, SetConfiguration, or Stop
// would deadlock the foreground thread.
TEST(UsbPeripheralSameThreadNoSyncCallsTest, LifecycleRunsWithoutBlocking) {
  fdf_testing::DriverRuntime runtime;
  auto* fg_dispatcher = runtime.GetForegroundDispatcher()->async_dispatcher();

  FakeDevice dci;
  SameThreadMetadataServer<fuchsia_boot_metadata::SerialNumberMetadata> serial_srv(
      fuchsia_boot_metadata::SerialNumberMetadata{{.serial_number = "Same-thread serial"}});
  SameThreadMetadataServer<fuchsia_boot_metadata::MacAddressMetadata> mac_srv(
      fuchsia_boot_metadata::MacAddressMetadata{
          {.mac_address =
               fuchsia_net::MacAddress{{.octets = {0x10, 0x20, 0x30, 0x40, 0x50, 0x60}}}}});
  FakeBlockingNode fake_node(fg_dispatcher);
  fake_node.set_auto_close_on_remove(true);

  auto env_dispatcher = runtime.StartBackgroundDispatcher();
  std::optional<async_patterns::TestDispatcherBound<
      fdf_testing::internal::EnvWrapper<SameThreadPeersEnvironment>>>
      env_wrapper(std::in_place, env_dispatcher->async_dispatcher(), std::in_place);
  env_wrapper->SyncCall(
      [&](auto* env) { env->user_env().Init(fg_dispatcher, &dci, &serial_srv, &mac_srv); });

  auto start_args =
      env_wrapper->SyncCall(&fdf_testing::internal::EnvWrapper<SameThreadPeersEnvironment>::Init);
  auto outgoing_client = env_wrapper->SyncCall(
      &fdf_testing::internal::EnvWrapper<SameThreadPeersEnvironment>::TakeOutgoingClient);
  start_args.node(fake_node.CreateClient());
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  start_args.config().emplace(config.ToVmo());

  std::optional<fdf_testing::internal::DriverUnderTest<UsbPeripheral>> dut(std::in_place);
  ASSERT_OK(runtime.RunToCompletion(dut->Start(std::move(start_args))));
  EXPECT_EQ((**dut)->SnapshotState(), UsbPeripheral::DeviceState::kWaitForFunctionBind);

  auto [svc_client, svc_server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
  ASSERT_OK(fdio_open3_at(
      outgoing_client.handle()->get(), "/svc",
      uint64_t{fuchsia_io::wire::kPermReadable | fuchsia_io::wire::Flags::kProtocolDirectory},
      svc_server.TakeChannel().release()));
  zx::result client_end = component::ConnectAtMember<fperipheral::Service::Device>(svc_client);
  ASSERT_OK(client_end);
  fidl::WireClient<fperipheral::Device> client(std::move(client_end.value()), fg_dispatcher);

  bool cleared = false;
  client->ClearFunctions().ThenExactlyOnce(
      [&](fidl::WireUnownedResult<fperipheral::Device::ClearFunctions>& res) {
        EXPECT_TRUE(res.ok()) << res.FormatDescription();
        cleared = true;
      });
  runtime.RunUntil([&] { return cleared; }, zx::duration::infinite());
  EXPECT_EQ((**dut)->SnapshotState(), UsbPeripheral::DeviceState::kNoConfiguration);

  fidl::Arena arena;
  fperipheral::wire::DeviceDescriptor device_desc =
      PeripheralReadyTestBase<false>::CreateTestDeviceDescriptor();
  auto configs = PeripheralReadyTestBase<false>::CreateTestFunctionDescriptors(arena);

  bool configured = false;
  client->SetConfiguration(device_desc, configs)
      .ThenExactlyOnce([&](fidl::WireUnownedResult<fperipheral::Device::SetConfiguration>& res) {
        EXPECT_TRUE(res.ok()) << res.FormatDescription();
        if (res.ok()) {
          EXPECT_TRUE(res->is_ok()) << zx_status_get_string(res->error_value());
        }
        configured = true;
      });
  runtime.RunUntil([&] { return configured; }, zx::duration::infinite());
  EXPECT_EQ((**dut)->SnapshotState(), UsbPeripheral::DeviceState::kWaitForFunctionBind);

  client = {};
  ASSERT_OK(runtime.RunToCompletion(dut->PrepareStop()));
  dut.reset();
  env_wrapper.reset();
  runtime.RunUntilIdle();
}

// Verifies that when ClearFunctions() arrives while async AddFunctionDevices() is in flight on the
// same foreground dispatcher:
// 1. Overlapping SetConfiguration() is rejected with ZX_ERR_ALREADY_BOUND.
// 2. ClearFunctions() is deferred until the in-flight AddChild completes.
// 3. Once AddChild completes, SetConfiguration() finishes with ZX_ERR_CANCELED, the created child
//    node receives Remove(), and ClearFunctions() completes after the child unbinds.
TEST_F(UsbPeripheralLiveDestroyTest, ClearFunctionsDeferredDuringInFlightAsyncAddChild) {
  auto* fg_dispatcher = runtime_.GetForegroundDispatcher()->async_dispatcher();
  FakeBlockingNode fake_node(fg_dispatcher);

  auto start_args = env_wrapper_->SyncCall(
      &fdf_testing::internal::EnvWrapper<UsbPeripheralTestEnvironment>::Init);
  outgoing_client_ = env_wrapper_->SyncCall(
      &fdf_testing::internal::EnvWrapper<UsbPeripheralTestEnvironment>::TakeOutgoingClient);
  start_args.node(fake_node.CreateClient());
  start_args.config().emplace(usb_peripheral_config::Config{}.ToVmo());

  dut_.emplace();
  ASSERT_OK(runtime_.RunToCompletion(dut_->Start(std::move(start_args))));
  EXPECT_EQ((**dut_)->SnapshotState(), UsbPeripheral::DeviceState::kNoConfiguration);

  auto periph_ep = Connect<fperipheral::Service::Device>();
  ASSERT_OK(periph_ep);
  fidl::WireClient<fperipheral::Device> periph(std::move(periph_ep.value()), fg_dispatcher);

  fake_node.set_hold_function_add_child(true);

  fidl::Arena arena;
  fperipheral::wire::DeviceDescriptor device_desc =
      PeripheralReadyTestBase<false>::CreateTestDeviceDescriptor();
  auto configs = PeripheralReadyTestBase<false>::CreateTestFunctionDescriptors(arena);

  bool first_set_done = false;
  zx_status_t first_set_status = ZX_OK;
  periph->SetConfiguration(device_desc, configs)
      .ThenExactlyOnce([&](fidl::WireUnownedResult<fperipheral::Device::SetConfiguration>& res) {
        EXPECT_TRUE(res.ok()) << res.FormatDescription();
        if (res.ok()) {
          first_set_status = res->is_ok() ? ZX_OK : res->error_value();
        }
        first_set_done = true;
      });

  runtime_.RunUntil([&] { return fake_node.has_held_add_child(); }, zx::duration::infinite());
  EXPECT_FALSE(first_set_done);

  // Overlapping SetConfiguration() must be rejected immediately.
  bool dup_set_done = false;
  zx_status_t dup_set_status = ZX_OK;
  periph->SetConfiguration(device_desc, configs)
      .ThenExactlyOnce([&](fidl::WireUnownedResult<fperipheral::Device::SetConfiguration>& res) {
        EXPECT_TRUE(res.ok()) << res.FormatDescription();
        if (res.ok()) {
          dup_set_status = res->is_ok() ? ZX_OK : res->error_value();
        }
        dup_set_done = true;
      });
  runtime_.RunUntil([&] { return dup_set_done; }, zx::duration::infinite());
  EXPECT_STATUS(dup_set_status, ZX_ERR_ALREADY_BOUND);

  // ClearFunctions() must be deferred until the in-flight AddChild finishes.
  bool clear_done = false;
  periph->ClearFunctions().ThenExactlyOnce(
      [&](fidl::WireUnownedResult<fperipheral::Device::ClearFunctions>& res) {
        EXPECT_TRUE(res.ok()) << res.FormatDescription();
        clear_done = true;
      });
  DrainForegroundDispatcher();
  EXPECT_FALSE(clear_done);
  EXPECT_FALSE(first_set_done);
  ASSERT_NE(fake_node.function_controller(), nullptr);
  EXPECT_FALSE(fake_node.function_controller()->remove_called());

  // Complete the held AddChild. SetConfiguration should cancel and ClearFunctions should issue
  // Remove() on the newly added child node.
  fake_node.ReplyHeldAddChild(fit::ok());
  runtime_.RunUntil(
      [&] { return first_set_done && fake_node.function_controller()->remove_called(); },
      zx::duration::infinite());
  EXPECT_STATUS(first_set_status, ZX_ERR_CANCELED);
  EXPECT_FALSE(clear_done);

  // Simulate DriverManager finishing node removal by closing the NodeController server channel.
  fake_node.function_controller()->Close();
  runtime_.RunUntil([&] { return clear_done; }, zx::duration::infinite());
  EXPECT_EQ((**dut_)->SnapshotState(), UsbPeripheral::DeviceState::kNoConfiguration);

  periph = {};
  dut_.reset();
  DrainForegroundDispatcher();
  DrainForegroundDispatcher();
}

// Verifies that destroying UsbPeripheral on a live foreground dispatcher while an async
// SetConfiguration() / AddChild() call is still in flight cancels cleanly without asserting on an
// uncompleted SetConfigurationCompleter::Async or hitting UAF when the held AddChild later replies.
TEST_F(UsbPeripheralLiveDestroyTest, LiveDestroyDuringInFlightAsyncAddChild) {
  auto* fg_dispatcher = runtime_.GetForegroundDispatcher()->async_dispatcher();
  FakeBlockingNode fake_node(fg_dispatcher);

  auto start_args = env_wrapper_->SyncCall(
      &fdf_testing::internal::EnvWrapper<UsbPeripheralTestEnvironment>::Init);
  outgoing_client_ = env_wrapper_->SyncCall(
      &fdf_testing::internal::EnvWrapper<UsbPeripheralTestEnvironment>::TakeOutgoingClient);
  start_args.node(fake_node.CreateClient());
  start_args.config().emplace(usb_peripheral_config::Config{}.ToVmo());

  dut_.emplace();
  ASSERT_OK(runtime_.RunToCompletion(dut_->Start(std::move(start_args))));

  auto periph_ep = Connect<fperipheral::Service::Device>();
  ASSERT_OK(periph_ep);
  fidl::WireClient<fperipheral::Device> periph(std::move(periph_ep.value()), fg_dispatcher);

  fake_node.set_hold_function_add_child(true);

  fidl::Arena arena;
  fperipheral::wire::DeviceDescriptor device_desc =
      PeripheralReadyTestBase<false>::CreateTestDeviceDescriptor();
  auto configs = PeripheralReadyTestBase<false>::CreateTestFunctionDescriptors(arena);

  bool set_done = false;
  periph->SetConfiguration(device_desc, configs)
      .ThenExactlyOnce([&](fidl::WireUnownedResult<fperipheral::Device::SetConfiguration>& res) {
        EXPECT_FALSE(res.ok());
        set_done = true;
      });
  runtime_.RunUntil([&] { return fake_node.has_held_add_child(); }, zx::duration::infinite());

  // Destroy UsbPeripheral while both SetConfiguration and child_node_->AddChild are in flight.
  dut_.reset();
  fake_node.ReplyHeldAddChild(fit::ok());
  runtime_.RunUntil([&] { return set_done; }, zx::duration::infinite());
  periph = {};
  DrainForegroundDispatcher();
  DrainForegroundDispatcher();
}

// Verifies that when Stop() arrives while async AddFunctionDevices() is in flight:
// 1. Stop() is deferred until the in-flight AddChild completes.
// 2. Once AddChild completes, SetConfiguration() finishes with ZX_ERR_CANCELED, UsbPeripheral
//    transitions to kStoppingDriver and removes the child node, and PrepareStop() completes only
//    after the child unbinds while keeping state_ at kStoppingDriver.
TEST_F(UsbPeripheralLiveDestroyTest, StopDeferredDuringInFlightAsyncAddChild) {
  auto* fg_dispatcher = runtime_.GetForegroundDispatcher()->async_dispatcher();
  FakeBlockingNode fake_node(fg_dispatcher);

  auto start_args = env_wrapper_->SyncCall(
      &fdf_testing::internal::EnvWrapper<UsbPeripheralTestEnvironment>::Init);
  outgoing_client_ = env_wrapper_->SyncCall(
      &fdf_testing::internal::EnvWrapper<UsbPeripheralTestEnvironment>::TakeOutgoingClient);
  start_args.node(fake_node.CreateClient());
  start_args.config().emplace(usb_peripheral_config::Config{}.ToVmo());

  dut_.emplace();
  ASSERT_OK(runtime_.RunToCompletion(dut_->Start(std::move(start_args))));
  EXPECT_EQ((**dut_)->SnapshotState(), UsbPeripheral::DeviceState::kNoConfiguration);

  auto periph_ep = Connect<fperipheral::Service::Device>();
  ASSERT_OK(periph_ep);
  fidl::WireClient<fperipheral::Device> periph(std::move(periph_ep.value()), fg_dispatcher);

  fake_node.set_hold_function_add_child(true);

  fidl::Arena arena;
  fperipheral::wire::DeviceDescriptor device_desc =
      PeripheralReadyTestBase<false>::CreateTestDeviceDescriptor();
  auto configs = PeripheralReadyTestBase<false>::CreateTestFunctionDescriptors(arena);

  bool set_done = false;
  zx_status_t set_status = ZX_OK;
  periph->SetConfiguration(device_desc, configs)
      .ThenExactlyOnce([&](fidl::WireUnownedResult<fperipheral::Device::SetConfiguration>& res) {
        EXPECT_TRUE(res.ok()) << res.FormatDescription();
        if (res.ok()) {
          set_status = res->is_ok() ? ZX_OK : res->error_value();
        }
        set_done = true;
      });
  runtime_.RunUntil([&] { return fake_node.has_held_add_child(); }, zx::duration::infinite());

  auto stop_task = dut_->PrepareStop();
  DrainForegroundDispatcher();
  EXPECT_FALSE(set_done);
  EXPECT_EQ((**dut_)->SnapshotState(), UsbPeripheral::DeviceState::kWaitForFunctionBind);
  ASSERT_NE(fake_node.function_controller(), nullptr);
  EXPECT_FALSE(fake_node.function_controller()->remove_called());

  fake_node.ReplyHeldAddChild(fit::ok());
  runtime_.RunUntil([&] { return set_done && fake_node.function_controller()->remove_called(); },
                    zx::duration::infinite());
  EXPECT_STATUS(set_status, ZX_ERR_CANCELED);
  EXPECT_EQ((**dut_)->SnapshotState(), UsbPeripheral::DeviceState::kStoppingDriver);

  fake_node.function_controller()->Close();
  ASSERT_OK(runtime_.RunToCompletion(std::move(stop_task)));
  EXPECT_EQ((**dut_)->SnapshotState(), UsbPeripheral::DeviceState::kStoppingDriver);
  EXPECT_EQ((**dut_)->functions_count_for_testing(), 0u);

  periph = {};
  dut_.reset();
  DrainForegroundDispatcher();
  DrainForegroundDispatcher();
}

// Verifies that when all async AddChild calls fail during SetDefaultConfig(), UsbPeripheral rolls
// back stale function/configuration entries to kNoConfiguration so a subsequent SetConfiguration()
// succeeds.
TEST_F(UsbPeripheralLiveDestroyTest, SetDefaultConfigRollsBackWhenAllAddChildFail) {
  auto* fg_dispatcher = runtime_.GetForegroundDispatcher()->async_dispatcher();
  FakeBlockingNode fake_node(fg_dispatcher);
  fake_node.set_fail_function_add_child(true);

  auto start_args = env_wrapper_->SyncCall(
      &fdf_testing::internal::EnvWrapper<UsbPeripheralTestEnvironment>::Init);
  outgoing_client_ = env_wrapper_->SyncCall(
      &fdf_testing::internal::EnvWrapper<UsbPeripheralTestEnvironment>::TakeOutgoingClient);
  start_args.node(fake_node.CreateClient());
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  start_args.config().emplace(config.ToVmo());

  dut_.emplace();
  ASSERT_OK(runtime_.RunToCompletion(dut_->Start(std::move(start_args))));
  EXPECT_EQ((**dut_)->SnapshotState(), UsbPeripheral::DeviceState::kNoConfiguration);
  EXPECT_EQ((**dut_)->active_functions_count(), 0u);
  EXPECT_EQ((**dut_)->functions_count_for_testing(), 0u);
  EXPECT_FALSE((**dut_)->HasActiveFunctionsForTesting());

  fake_node.set_fail_function_add_child(false);
  fake_node.set_auto_close_on_remove(true);
  auto periph_ep = Connect<fperipheral::Service::Device>();
  ASSERT_OK(periph_ep);
  fidl::WireClient<fperipheral::Device> periph(std::move(periph_ep.value()), fg_dispatcher);

  fidl::Arena arena;
  fperipheral::wire::DeviceDescriptor device_desc =
      PeripheralReadyTestBase<false>::CreateTestDeviceDescriptor();
  auto configs = PeripheralReadyTestBase<false>::CreateTestFunctionDescriptors(arena);

  bool set_done = false;
  periph->SetConfiguration(device_desc, configs)
      .ThenExactlyOnce([&](fidl::WireUnownedResult<fperipheral::Device::SetConfiguration>& res) {
        EXPECT_TRUE(res.ok()) << res.FormatDescription();
        if (res.ok()) {
          EXPECT_TRUE(res->is_ok()) << zx_status_get_string(res->error_value());
        }
        set_done = true;
      });
  runtime_.RunUntil([&] { return set_done; }, zx::duration::infinite());
  EXPECT_EQ((**dut_)->SnapshotState(), UsbPeripheral::DeviceState::kWaitForFunctionBind);

  periph = {};
  ASSERT_OK(runtime_.RunToCompletion(dut_->PrepareStop()));
  dut_.reset();
  DrainForegroundDispatcher();
  DrainForegroundDispatcher();
}

// Verifies that a MacAddressMetadata error fails Start() when SerialNumberMetadata is absent, but
// is treated as optional and ignored when SerialNumberMetadata is present.
TEST(UsbPeripheralSameThreadNoSyncCallsTest, MacMetadataErrorBehaviorWithAndWithoutSerialMetadata) {
  auto run_start = [](bool provide_serial) -> zx::result<> {
    fdf_testing::DriverRuntime runtime;
    auto* fg_dispatcher = runtime.GetForegroundDispatcher()->async_dispatcher();

    FakeDevice dci;
    SameThreadMetadataServer<fuchsia_boot_metadata::SerialNumberMetadata> serial_srv(
        fuchsia_boot_metadata::SerialNumberMetadata{{.serial_number = "Valid serial"}});
    SameThreadMetadataServer<fuchsia_boot_metadata::MacAddressMetadata> mac_srv(ZX_ERR_IO);
    FakeBlockingNode fake_node(fg_dispatcher);

    auto env_dispatcher = runtime.StartBackgroundDispatcher();
    std::optional<async_patterns::TestDispatcherBound<
        fdf_testing::internal::EnvWrapper<SameThreadPeersEnvironment>>>
        env_wrapper(std::in_place, env_dispatcher->async_dispatcher(), std::in_place);
    env_wrapper->SyncCall([&](auto* env) {
      env->user_env().Init(fg_dispatcher, &dci, provide_serial ? &serial_srv : nullptr, &mac_srv);
    });

    auto start_args =
        env_wrapper->SyncCall(&fdf_testing::internal::EnvWrapper<SameThreadPeersEnvironment>::Init);
    start_args.node(fake_node.CreateClient());
    start_args.config().emplace(usb_peripheral_config::Config{}.ToVmo());

    std::optional<fdf_testing::internal::DriverUnderTest<UsbPeripheral>> dut(std::in_place);
    zx::result<> start_res = runtime.RunToCompletion(dut->Start(std::move(start_args)));
    if (start_res.is_ok()) {
      EXPECT_OK(runtime.RunToCompletion(dut->PrepareStop()));
    }
    dut.reset();
    env_wrapper.reset();
    runtime.RunUntilIdle();
    return start_res;
  };

  EXPECT_STATUS(run_start(/*provide_serial=*/false).status_value(), ZX_ERR_IO);
  EXPECT_OK(run_start(/*provide_serial=*/true));
}

// Verifies that when driver Stop() arrives while DisconnectEndpoint is in flight during teardown,
// UsbPeripheral waits for DisconnectEndpoint to finish before removing child function nodes and
// completing PrepareStop().
TEST_F(UsbPeripheralLiveDestroyTest, DriverStopWaitsForInFlightDisconnectEndpoint) {
  auto* fg_dispatcher = runtime_.GetForegroundDispatcher()->async_dispatcher();
  FakeBlockingNode fake_node(fg_dispatcher);
  fake_node.set_auto_close_on_remove(true);

  auto start_args = env_wrapper_->SyncCall(
      &fdf_testing::internal::EnvWrapper<UsbPeripheralTestEnvironment>::Init);
  outgoing_client_ = env_wrapper_->SyncCall(
      &fdf_testing::internal::EnvWrapper<UsbPeripheralTestEnvironment>::TakeOutgoingClient);
  start_args.node(fake_node.CreateClient());
  usb_peripheral_config::Config config;
  config.functions() = {"test"};
  start_args.config().emplace(config.ToVmo());

  dut_.emplace();
  ASSERT_OK(runtime_.RunToCompletion(dut_->Start(std::move(start_args))));
  EXPECT_EQ((**dut_)->SnapshotState(), UsbPeripheral::DeviceState::kWaitForFunctionBind);

  auto fn_ep = Connect<ffunction::UsbFunctionService::Device>("function-000");
  ASSERT_OK(fn_ep);
  fidl::WireClient<ffunction::UsbFunction> fn_client(std::move(fn_ep.value()), fg_dispatcher);

  fidl::Arena arena;
  auto ep_req = fidl::VectorView<ffunction::wire::EndpointResource>(arena, 1);
  auto external_ep = fidl::Endpoints<fendpoint::Endpoint>::Create();
  ep_req[0].direction = fdescriptor::wire::EndpointDirection::kOut;
  ep_req[0].ep_info = BulkEpInfo(arena);
  ep_req[0].max_packet_size = 512;
  ep_req[0].endpoint = std::move(external_ep.server);

  bool alloc_done = false;
  uint8_t ep_addr = 0;
  fn_client->AllocResources(1, ep_req, {})
      .ThenExactlyOnce([&](fidl::WireUnownedResult<ffunction::UsbFunction::AllocResources>& res) {
        EXPECT_TRUE(res.ok()) << res.FormatDescription();
        if (res.ok() && res->is_ok() && !res->value()->endpoint_addrs.empty()) {
          ep_addr = res->value()->endpoint_addrs[0];
        }
        alloc_done = true;
      });
  runtime_.RunUntil([&] { return alloc_done; }, zx::duration::infinite());
  ASSERT_NE(ep_addr, 0u);

  std::mutex hold_lock;
  std::optional<std::pair<uint8_t, FakeDevice::DisconnectEndpointCompleterAsync>> held_disconnect;
  auto disconnect_arrived = std::make_shared<libsync::Completion>();
  auto cleanup = fit::defer([&] {
    env_wrapper_->SyncCall(
        [](auto* env) { env->user_env().dci().set_on_disconnect_endpoint_async(nullptr); });
    std::optional<std::pair<uint8_t, FakeDevice::DisconnectEndpointCompleterAsync>> pending;
    {
      std::scoped_lock guard(hold_lock);
      pending = std::move(held_disconnect);
      held_disconnect.reset();
    }
    if (pending.has_value()) {
      env_wrapper_->SyncCall([&](auto* env) {
        env->user_env().dci().CompleteDisconnectEndpoint(pending->first,
                                                         std::move(pending->second));
      });
    }
  });

  env_wrapper_->SyncCall([&](auto* env) {
    env->user_env().dci().clear_disconnected_endpoints();
    env->user_env().dci().set_on_disconnect_endpoint_async(
        [&](uint8_t addr, FakeDevice::DisconnectEndpointCompleterAsync completer) {
          {
            std::scoped_lock guard(hold_lock);
            held_disconnect.emplace(addr, std::move(completer));
          }
          // Wake `runtime_.RunUntil` on the foreground dispatcher because DCI runs on
          // `env_wrapper_`.
          async::PostTask(fg_dispatcher, [disconnect_arrived] { disconnect_arrived->Signal(); });
        });
  });

  // Closing the function channel triggers ReleaseResources() -> DisconnectEndpoint(ep_addr).
  fn_client = {};
  runtime_.RunUntil([&] { return disconnect_arrived->signaled(); }, zx::duration::infinite());

  auto periph_ep = Connect<fperipheral::Service::Device>();
  ASSERT_OK(periph_ep);
  fidl::WireClient<fperipheral::Device> periph_client(std::move(periph_ep.value()), fg_dispatcher);

  // Driver Stop() arrives while DisconnectEndpoint is in flight; child removal and PrepareStop()
  // must wait until DisconnectEndpoint completes.
  auto stop_task = dut_->PrepareStop();
  DrainForegroundDispatcher();
  bool cfg_cleared = false;
  periph_client->GetConfiguration().ThenExactlyOnce(
      [&](fidl::WireUnownedResult<fperipheral::Device::GetConfiguration>& res) {
        EXPECT_TRUE(res.ok()) << res.FormatDescription();
        if (res.ok()) {
          EXPECT_TRUE(res->is_ok());
          if (res->is_ok()) {
            EXPECT_TRUE(res->value()->config_descriptors.empty());
            EXPECT_EQ(res->value()->device_desc.b_num_configurations, 0);
          }
        }
        cfg_cleared = true;
      });
  runtime_.RunUntil([&] { return cfg_cleared; }, zx::duration::infinite());
  periph_client = {};
  EXPECT_EQ((**dut_)->SnapshotState(), UsbPeripheral::DeviceState::kStoppingDriver);
  ASSERT_NE(fake_node.function_controller(), nullptr);
  EXPECT_FALSE(fake_node.function_controller()->remove_called());

  std::optional<std::pair<uint8_t, FakeDevice::DisconnectEndpointCompleterAsync>> pending;
  {
    std::scoped_lock guard(hold_lock);
    pending = std::move(held_disconnect);
    held_disconnect.reset();
  }
  ASSERT_TRUE(pending.has_value());
  EXPECT_EQ(pending->first, ep_addr);
  env_wrapper_->SyncCall([&](auto* env) {
    env->user_env().dci().CompleteDisconnectEndpoint(pending->first, std::move(pending->second));
  });

  ASSERT_OK(runtime_.RunToCompletion(std::move(stop_task)));
  EXPECT_TRUE(fake_node.function_controller()->remove_called());
  EXPECT_EQ((**dut_)->SnapshotState(), UsbPeripheral::DeviceState::kStoppingDriver);
  EXPECT_EQ((**dut_)->functions_count_for_testing(), 0u);
  env_wrapper_->SyncCall([ep_addr](auto* env) {
    EXPECT_THAT(env->user_env().dci().disconnected_endpoints(), testing::ElementsAre(ep_addr));
  });

  dut_.reset();
  DrainForegroundDispatcher();
  DrainForegroundDispatcher();
}

}  // namespace
}  // namespace usb_peripheral::test
