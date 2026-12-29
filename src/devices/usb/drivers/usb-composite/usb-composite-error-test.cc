// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <lib/driver/testing/cpp/scoped_global_logger.h>

#include <usb/descriptors.h>
#include <zxtest/zxtest.h>

#include "src/devices/usb/drivers/usb-composite/test-helper.h"
#include "src/devices/usb/drivers/usb-composite/usb-composite-test-fixture.h"
#include "src/devices/usb/drivers/usb-composite/usb-composite.h"
#include "src/devices/usb/drivers/usb-composite/usb-interface.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace usb_composite {

// Tests in this binary intentionally trigger ERROR logs from usb-composite / usb-interface.
TEST(UsbCompositeErrorTest, RejectInvalidEndpointDescriptorsTest) {
  fdf_testing::ScopedGlobalLogger logger;
  UsbComposite composite;
  MockUsb usb;

  for (uint8_t bad_ep : {uint8_t{0x00}, uint8_t{0x80}, uint8_t{0x11}}) {
    struct __PACKED {
      usb_interface_descriptor_t intf;
      usb_endpoint_descriptor_t ep;
    } bad_desc = {
        .intf = {
            .b_length = sizeof(usb_interface_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
            .b_interface_number = 0,
            .b_alternate_setting = 0,
            .b_num_endpoints = 1,
            .b_interface_class = 1,
        },
        .ep = {
            .b_length = sizeof(usb_endpoint_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
            .b_endpoint_address = bad_ep,
            .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
            .w_max_packet_size = 512,
        },
    };
    auto endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb::Usb>();
    ASSERT_OK(endpoints);
    zx::result ifc = UsbInterface::Create(&composite, ddk::UsbProtocolClient(usb.GetProto()),
                                          std::move(endpoints->client), &bad_desc.intf,
                                          sizeof(bad_desc), /*dispatcher=*/nullptr);
    EXPECT_STATUS(ifc.status_value(), ZX_ERR_INTERNAL, "Expected failure for ep 0x%02x", bad_ep);
  }
}

constexpr struct iad_error_config_t {
  usb_configuration_descriptor_t config;
  usb_interface_assoc_descriptor_t association;
  usb_interface_descriptor_t interface0;
  usb_interface_descriptor_t interface1;
} kTestIadError = {
    .config = {
        .b_length = sizeof(usb_configuration_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration),
        .w_total_length = sizeof(iad_error_config_t),
        .b_num_interfaces = 2,
        .b_configuration_value = 0,
        .i_configuration = 0,
        .bm_attributes =
            fdescriptor::kConfigurationReserved7 | fdescriptor::kConfigurationSelfPowered,
        .b_max_power = 4,
    },
    .association = {
        .b_length = sizeof(usb_interface_assoc_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterfaceAssociation),
        .b_first_interface = 0,
        .b_interface_count = 1,
        .b_function_class = 1,
        .b_function_sub_class = 1,
        .b_function_protocol = 1,
        .i_function = 0,
    },
    .interface0 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 0,
        .b_alternate_setting = 0,
        .b_num_endpoints = 0,
        .b_interface_class = 1,
        .b_interface_sub_class = 1,
        .b_interface_protocol = 1,
        .i_interface = 0,
    },
    .interface1 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 1,
        .b_alternate_setting = 0,
        .b_num_endpoints = 0,
        .b_interface_class = 12,
        .b_interface_sub_class = 3,
        .b_interface_protocol = 6,
        .i_interface = 0,
    },
};

using AssociationErrorCompositeTest = UsbCompositeTest<&kTestIadError>;

template <>
void AssociationErrorCompositeTest::ExpectConfigureEndpoints(MockUsb& usb) {}

TEST_F(AssociationErrorCompositeTest, DuplicateIadRollbackPreservesClaimedStatusTest) {
  driver_test_.RunInDriverContext([](UsbComposite& driver) {
    UsbInterface* intf1 = GetInterface(driver, 1);
    ASSERT_NOT_NULL(intf1);

    // A duplicate IAD that reserves available interface 2 before conflicting on interface 0
    // rolls back interface 2 to AVAILABLE and preserves asc-000's CLAIMED status.
    ASSERT_TRUE(IsInterfaceAvailable(driver, 2));
    struct __PACKED {
      usb_interface_assoc_descriptor_t assoc;
      usb_interface_descriptor_t intf2;
      usb_interface_descriptor_t intf0;
    } duplicate_iad = {
        .assoc = {
            .b_length = sizeof(usb_interface_assoc_descriptor_t),
            .b_descriptor_type =
                fidl::ToUnderlying(fdescriptor::DescriptorType::kInterfaceAssociation),
            .b_first_interface = 2,
            .b_interface_count = 2,
            .b_function_class = 1,
            .b_function_sub_class = 1,
            .b_function_protocol = 1,
            .i_function = 0,
        },
        .intf2 = {
            .b_length = sizeof(usb_interface_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
            .b_interface_number = 2,
            .b_alternate_setting = 0,
            .b_num_endpoints = 0,
        },
        .intf0 = {
            .b_length = sizeof(usb_interface_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
            .b_interface_number = 0,
            .b_alternate_setting = 0,
            .b_num_endpoints = 0,
        },
    };
    EXPECT_EQ(AddInterfaceAssoc(driver, &duplicate_iad.assoc, sizeof(duplicate_iad)),
              ZX_ERR_ALREADY_BOUND);
    EXPECT_TRUE(IsInterfaceAvailable(driver, 2));
    EXPECT_EQ(intf1->UsbCompositeClaimInterface(&kTestIadError.interface0,
                                                sizeof(kTestIadError.interface0)),
              ZX_ERR_ALREADY_BOUND);

    // An IAD containing no interfaces fails with ZX_ERR_INVALID_ARGS.
    usb_interface_assoc_descriptor_t empty_iad = duplicate_iad.assoc;
    empty_iad.b_interface_count = 0;
    EXPECT_EQ(AddInterfaceAssoc(driver, &empty_iad, sizeof(empty_iad)), ZX_ERR_INVALID_ARGS);
  });
}

TEST_F(AssociationErrorCompositeTest, CreateFailureRollsBackReservedStatusesTest) {
  struct __PACKED {
    usb_interface_assoc_descriptor_t assoc;
    usb_interface_descriptor_t intf2;
    usb_endpoint_descriptor_t ep2;
    usb_interface_descriptor_t intf3;
  } failing_iad = {
      .assoc = {
          .b_length = sizeof(usb_interface_assoc_descriptor_t),
          .b_descriptor_type =
              fidl::ToUnderlying(fdescriptor::DescriptorType::kInterfaceAssociation),
          .b_first_interface = 2,
          .b_interface_count = 2,
          .b_function_class = 1,
          .b_function_sub_class = 1,
          .b_function_protocol = 1,
          .i_function = 0,
      },
      .intf2 = {
          .b_length = sizeof(usb_interface_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
          .b_interface_number = 2,
          .b_alternate_setting = 0,
          .b_num_endpoints = 1,
          .b_interface_class = 1,
      },
      .ep2 = {
          .b_length = sizeof(usb_endpoint_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
          .b_endpoint_address = 0x85,
          .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
          .w_max_packet_size = 512,
      },
      .intf3 = {
          .b_length = sizeof(usb_interface_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
          .b_interface_number = 3,
          .b_alternate_setting = 0,
          .b_num_endpoints = 0,
          .b_interface_class = 1,
      },
  };

  WithUsb([&](MockUsb& usb) { usb.ExpectEnableEndpoint(ZX_ERR_IO, failing_iad.ep2, {}, true); });
  driver_test_.RunInDriverContext([&](UsbComposite& driver) {
    ASSERT_TRUE(IsInterfaceAvailable(driver, 2));
    ASSERT_TRUE(IsInterfaceAvailable(driver, 3));
    EXPECT_EQ(AddInterfaceAssoc(driver, &failing_iad.assoc, sizeof(failing_iad)), ZX_ERR_IO);
    EXPECT_TRUE(IsInterfaceAvailable(driver, 2));
    EXPECT_TRUE(IsInterfaceAvailable(driver, 3));
  });
}

constexpr struct duplicate_iad_config_t {
  usb_configuration_descriptor_t config;
  usb_interface_descriptor_t interface0;
  usb_interface_assoc_descriptor_t duplicate_association;
  usb_interface_descriptor_t dup_interface0;
  usb_endpoint_descriptor_t dup_ep;
  usb_interface_assoc_descriptor_t trailing_association;
  usb_interface_descriptor_t trailing_interface1;
  usb_endpoint_descriptor_t trailing_ep;
} kTestDuplicateIad = {
    .config = {
        .b_length = sizeof(usb_configuration_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration),
        .w_total_length = sizeof(duplicate_iad_config_t),
        .b_num_interfaces = 3,
        .b_configuration_value = 0,
        .i_configuration = 0,
        .bm_attributes =
            fdescriptor::kConfigurationReserved7 | fdescriptor::kConfigurationSelfPowered,
        .b_max_power = 4,
    },
    .interface0 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 0,
        .b_alternate_setting = 0,
        .b_num_endpoints = 0,
        .b_interface_class = 2,
        .b_interface_sub_class = 6,
        .b_interface_protocol = 0,
        .i_interface = 0,
    },
    .duplicate_association = {
        .b_length = sizeof(usb_interface_assoc_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterfaceAssociation),
        .b_first_interface = 0,
        .b_interface_count = 1,
        .b_function_class = 1,
        .b_function_sub_class = 0,
        .b_function_protocol = 0,
        .i_function = 0,
    },
    .dup_interface0 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 0,
        .b_alternate_setting = 0,
        .b_num_endpoints = 1,
        .b_interface_class = 1,
        .b_interface_sub_class = 0,
        .b_interface_protocol = 0,
        .i_interface = 0,
    },
    .dup_ep = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 0x83,
        .bm_attributes = 2,
        .w_max_packet_size = 512,
        .b_interval = 0,
    },
    .trailing_association = {
        .b_length = sizeof(usb_interface_assoc_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterfaceAssociation),
        .b_first_interface = 1,
        .b_interface_count = 1,
        .b_function_class = 1,
        .b_function_sub_class = 0,
        .b_function_protocol = 0,
        .i_function = 0,
    },
    .trailing_interface1 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 1,
        .b_alternate_setting = 0,
        .b_num_endpoints = 1,
        .b_interface_class = 1,
        .b_interface_sub_class = 0,
        .b_interface_protocol = 0,
        .i_interface = 0,
    },
    .trailing_ep = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 0x84,
        .bm_attributes = 2,
        .w_max_packet_size = 512,
        .b_interval = 0,
    },
};

TEST(DuplicateIadCompositeTest, RejectsDuplicateInterfaceWithoutEnablingEndpoints) {
  fdf_testing::BackgroundDriverTest<TestConfig> driver_test;
  driver_test.RunInEnvironmentTypeContext([](Environment& env) {
    ExpectCompositeDescriptorSetup(env.usb(), &kTestDuplicateIad, sizeof(kTestDuplicateIad), 0);
    // No EnableEndpoint expectations for dup_ep (0x83) or trailing_ep (0x84): the duplicate IAD
    // fails before enabling dup_ep, and the following consecutive IAD is skipped once an error is
    // recorded.
  });

  zx::result<> start_result = driver_test.StartDriver();
  EXPECT_STATUS(start_result.status_value(), ZX_ERR_ALREADY_BOUND);
  driver_test.RunInEnvironmentTypeContext([](Environment& env) { env.usb().VerifyAndClear(); });
}

TEST(DuplicateIadCompositeTest, RejectsFailingFinalIad) {
  struct __PACKED final_dup_iad_config_t {
    usb_configuration_descriptor_t config;
    usb_interface_descriptor_t interface0;
    usb_interface_assoc_descriptor_t duplicate_association;
    usb_interface_descriptor_t dup_interface0;
    usb_endpoint_descriptor_t dup_ep;
  } config = {
      .config = kTestDuplicateIad.config,
      .interface0 = kTestDuplicateIad.interface0,
      .duplicate_association = kTestDuplicateIad.duplicate_association,
      .dup_interface0 = kTestDuplicateIad.dup_interface0,
      .dup_ep = kTestDuplicateIad.dup_ep,
  };
  config.config.w_total_length = sizeof(config);
  config.config.b_num_interfaces = 2;

  fdf_testing::BackgroundDriverTest<TestConfig> driver_test;
  driver_test.RunInEnvironmentTypeContext([&](Environment& env) {
    ExpectCompositeDescriptorSetup(env.usb(), &config, sizeof(config), 0);
  });

  zx::result<> start_result = driver_test.StartDriver();
  EXPECT_STATUS(start_result.status_value(), ZX_ERR_ALREADY_BOUND);
  driver_test.RunInEnvironmentTypeContext([](Environment& env) { env.usb().VerifyAndClear(); });
}

TEST(DuplicateIadCompositeTest, RejectsFailingIadFollowedByStandaloneInterface) {
  struct __PACKED dup_iad_then_standalone_config_t {
    usb_configuration_descriptor_t config;
    usb_interface_descriptor_t interface0;
    usb_interface_assoc_descriptor_t duplicate_association;
    usb_interface_descriptor_t dup_interface0;
    usb_endpoint_descriptor_t dup_ep;
    usb_interface_descriptor_t standalone_interface1;
    usb_endpoint_descriptor_t standalone_ep;
  } config = {
      .config = kTestDuplicateIad.config,
      .interface0 = kTestDuplicateIad.interface0,
      .duplicate_association = kTestDuplicateIad.duplicate_association,
      .dup_interface0 = kTestDuplicateIad.dup_interface0,
      .dup_ep = kTestDuplicateIad.dup_ep,
      .standalone_interface1 = kTestDuplicateIad.trailing_interface1,
      .standalone_ep = kTestDuplicateIad.trailing_ep,
  };
  config.config.w_total_length = sizeof(config);
  config.config.b_num_interfaces = 3;

  fdf_testing::BackgroundDriverTest<TestConfig> driver_test;
  driver_test.RunInEnvironmentTypeContext([&](Environment& env) {
    ExpectCompositeDescriptorSetup(env.usb(), &config, sizeof(config), 0);
    // Neither dup_ep nor standalone_ep should be enabled because AddInterfaces() returns early on
    // the duplicate IAD failure before publishing standalone_interface1.
  });

  zx::result<> start_result = driver_test.StartDriver();
  EXPECT_STATUS(start_result.status_value(), ZX_ERR_ALREADY_BOUND);
  driver_test.RunInEnvironmentTypeContext([](Environment& env) { env.usb().VerifyAndClear(); });
}

TEST_F(AssociationErrorCompositeTest, AddCompositeServiceFailureRollsBackUsbServiceTest) {
  driver_test_.RunInDriverContext([](UsbComposite& driver) {
    constexpr std::string_view kInstanceName = "ifc-rollback-test";
    const std::shared_ptr<fdf::OutgoingDirectory>& outgoing = Outgoing(driver);
    // Pre-register a colliding composite Service instance so AddChild() succeeds on
    // AddService<UsbService> and then fails on AddService<Service>.
    ASSERT_OK(outgoing->AddService<fuchsia_hardware_usb_composite::Service>(
        fuchsia_hardware_usb_composite::Service::InstanceHandler({
            .device = [](fidl::ServerEnd<fuchsia_hardware_usb_composite::Composite>) {},
        }),
        kInstanceName));

    auto parent_endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb::Usb>();
    ASSERT_OK(parent_endpoints);
    zx::result intf = UsbInterface::Create(
        &driver, ddk::UsbProtocolClient(), std::move(parent_endpoints->client),
        &kTestIadError.interface1, sizeof(kTestIadError.interface1), driver.dispatcher());
    ASSERT_OK(intf);

    auto node_endpoints = fidl::CreateEndpoints<fuchsia_driver_framework::Node>();
    ASSERT_OK(node_endpoints);
    zx::result controller =
        (*intf)->AddChild(node_endpoints->client.borrow(), outgoing, kInstanceName, {});
    EXPECT_STATUS(controller.status_value(), ZX_ERR_ALREADY_EXISTS);

    // If AddChild() rolled back UsbService cleanly, adding UsbService with the same instance name
    // must succeed instead of returning ZX_ERR_ALREADY_EXISTS.
    EXPECT_OK(outgoing->AddService<fuchsia_hardware_usb::UsbService>(
        fuchsia_hardware_usb::UsbService::InstanceHandler({
            .device = [](fidl::ServerEnd<fuchsia_hardware_usb::Usb>) {},
        }),
        kInstanceName));
    EXPECT_OK(outgoing->RemoveService<fuchsia_hardware_usb::UsbService>(kInstanceName));
    EXPECT_OK(outgoing->RemoveService<fuchsia_hardware_usb_composite::Service>(kInstanceName));
  });
}

}  // namespace usb_composite
