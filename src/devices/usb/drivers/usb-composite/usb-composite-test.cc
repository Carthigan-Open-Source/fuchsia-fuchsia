// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/usb-composite/usb-composite.h"

#include <fidl/fuchsia.hardware.usb.composite/cpp/fidl.h>

#include <string>
#include <vector>

#include <usb/composite.h>
#include <usb/descriptors.h>
#include <zxtest/zxtest.h>

#include "src/devices/usb/drivers/usb-composite/usb-composite-test-fixture.h"
#include "src/devices/usb/drivers/usb-composite/usb-interface.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace usb_composite {

constexpr struct interface_config_t {
  usb_configuration_descriptor_t config;
  usb_interface_descriptor_t interface1;
  usb_endpoint_descriptor_t ep1_1;
  usb_ss_ep_comp_descriptor_t ss_companion1;
  usb_endpoint_descriptor_t ep1_2;
  usb_ss_ep_comp_descriptor_t ss_companion2;
  usb_interface_descriptor_t alt1_interface1;
  usb_endpoint_descriptor_t ep1_alt1_1;
  usb_endpoint_descriptor_t ep1_alt1_2;
  usb_interface_descriptor_t alt1_interface2;
  usb_interface_descriptor_t interface2;
  usb_endpoint_descriptor_t ep2_1;
  usb_interface_descriptor_t alt2_interface1;
  usb_endpoint_descriptor_t ep2_alt1_1;
  usb_interface_descriptor_t interface3;
} kTestInterface = {
    .config = {
        .b_length = sizeof(usb_configuration_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration),
        .w_total_length = sizeof(interface_config_t),
        .b_num_interfaces = 3,
        .b_configuration_value = 0,
        .i_configuration = 0,
        .bm_attributes =
            fdescriptor::kConfigurationReserved7 | fdescriptor::kConfigurationSelfPowered,
        .b_max_power = 4,
    },
    .interface1 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 0,
        .b_alternate_setting = 0,
        .b_num_endpoints = 2,
        .b_interface_class = 8,
        .b_interface_sub_class = 6,
        .b_interface_protocol = 80,
        .i_interface = 0,
    },
    .ep1_1 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 0x81,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .ss_companion1 = {
        .b_length = sizeof(usb_ss_ep_comp_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kSsEpCompanion),
        .b_max_burst = 3,
        .bm_attributes = 0,
        .w_bytes_per_interval = 0,
    },
    .ep1_2 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 2,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .ss_companion2 = {
        .b_length = sizeof(usb_ss_ep_comp_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kSsEpCompanion),
        .b_max_burst = 3,
        .bm_attributes = 0,
        .w_bytes_per_interval = 0,
    },
    .alt1_interface1 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 0,
        .b_alternate_setting = 1,
        .b_num_endpoints = 2,
        .b_interface_class = 8,
        .b_interface_sub_class = 6,
        .b_interface_protocol = 80,
        .i_interface = 0,
    },
    .ep1_alt1_1 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 0x85,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .ep1_alt1_2 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 3,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .alt1_interface2 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 0,
        .b_alternate_setting = 2,
        .b_num_endpoints = 0,
        .b_interface_class = 8,
        .b_interface_sub_class = 6,
        .b_interface_protocol = 80,
        .i_interface = 0,
    },
    .interface2 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 1,
        .b_alternate_setting = 0,
        .b_num_endpoints = 1,
        .b_interface_class = 5,
        .b_interface_sub_class = 7,
        .b_interface_protocol = 8,
        .i_interface = 0,
    },
    .ep2_1 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 0x82,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .alt2_interface1 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 1,
        .b_alternate_setting = 1,
        .b_num_endpoints = 1,
        .b_interface_class = 5,
        .b_interface_sub_class = 7,
        .b_interface_protocol = 8,
        .i_interface = 0,
    },
    .ep2_alt1_1 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 0x1,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .interface3 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 2,
        .b_alternate_setting = 0,
        .b_num_endpoints = 0,
        .b_interface_class = 12,
        .b_interface_sub_class = 3,
        .b_interface_protocol = 6,
        .i_interface = 0,
    },
};

// NoAssociationCompositeTest tests UsbComposite's ability to process interface descriptors
// that have no association descriptors.
using NoAssociationCompositeTest = UsbCompositeTest<&kTestInterface>;

template <>
void NoAssociationCompositeTest::ExpectConfigureEndpoints(MockUsb& usb) {
  usb.ExpectEnableEndpoint(ZX_OK, kTestInterface.ep1_2, kTestInterface.ss_companion2, true);
  usb.ExpectEnableEndpoint(ZX_OK, kTestInterface.ep1_1, kTestInterface.ss_companion1, true);
  usb.ExpectEnableEndpoint(ZX_OK, kTestInterface.ep2_1, {}, true);
}

TEST_F(NoAssociationCompositeTest, InitTest) {
  InitTest(std::vector<init_test_expected_values_t>{
      init_test_expected_values_t{
          .name = "ifc-000",
          .length = reinterpret_cast<uintptr_t>(&kTestInterface.interface2) -
                    reinterpret_cast<uintptr_t>(&kTestInterface.interface1),
          .start = reinterpret_cast<const uint8_t*>(&kTestInterface.interface1),
      },
      init_test_expected_values_t{
          .name = "ifc-001",
          .length = reinterpret_cast<uintptr_t>(&kTestInterface.interface3) -
                    reinterpret_cast<uintptr_t>(&kTestInterface.interface2),
          .start = reinterpret_cast<const uint8_t*>(&kTestInterface.interface2),
      },
      init_test_expected_values_t{
          .name = "ifc-002",
          .length = sizeof(kTestInterface.interface3),
          .start = reinterpret_cast<const uint8_t*>(&kTestInterface.interface3),
      },
  });
}

TEST_F(NoAssociationCompositeTest, ClaimInterfaceTest) {
  constexpr uint32_t kInterface2Len = static_cast<uint32_t>(
      offsetof(interface_config_t, interface3) - offsetof(interface_config_t, interface2));
  driver_test_.RunInDriverContext([](UsbComposite& driver) {
    UsbInterface* intf0 = GetInterface(driver, 0);
    ASSERT_NOT_NULL(intf0);

    // Null claimant or unknown interface fails.
    EXPECT_EQ(driver.ClaimInterface(2, nullptr, &kTestInterface.interface3,
                                    sizeof(kTestInterface.interface3)),
              ZX_ERR_INVALID_ARGS);
    EXPECT_EQ(driver.ClaimInterface(3, intf0, &kTestInterface.interface3,
                                    sizeof(kTestInterface.interface3)),
              ZX_ERR_INVALID_ARGS);

    // Success
    EXPECT_OK(driver.ClaimInterface(2, intf0, &kTestInterface.interface3,
                                    sizeof(kTestInterface.interface3)));
  });
  // Claiming an interface that has a child node removes that node, after which the interface is
  // destroyed.
  WaitForInterfaceRemoved("ifc-002");

  // Already claimed.
  SetClaimed(1);
  driver_test_.RunInDriverContext([&](UsbComposite& driver) {
    UsbInterface* intf0 = GetInterface(driver, 0);
    ASSERT_NOT_NULL(intf0);
    EXPECT_EQ(driver.ClaimInterface(1, intf0, &kTestInterface.interface2, kInterface2Len),
              ZX_ERR_ALREADY_BOUND);
  });
}

TEST_F(NoAssociationCompositeTest, ClaimInterfaceWhileAvailableTest) {
  // Simulate a claim arriving while PublishInterface() is in flight for interface 2 (status is
  // still AVAILABLE rather than CHILD_DEVICE). ClaimInterface() must remove the target (ifc-002)
  // and leave the claimant (ifc-000) active and owning both interfaces.
  SetAvailable(2);
  driver_test_.RunInDriverContext([](UsbComposite& driver) {
    UsbInterface* intf0 = GetInterface(driver, 0);
    ASSERT_NOT_NULL(intf0);

    EXPECT_OK(intf0->UsbCompositeClaimInterface(&kTestInterface.interface3,
                                                sizeof(kTestInterface.interface3)));
    EXPECT_EQ(GetInterface(driver, 0), intf0);
    EXPECT_EQ(GetInterface(driver, 2), intf0);
    EXPECT_TRUE(intf0->ContainsInterface(0));
    EXPECT_TRUE(intf0->ContainsInterface(2));
  });
  WaitForInterfaceRemoved("ifc-002");
}

TEST_F(NoAssociationCompositeTest, ClaimInterfacePreservesNonZeroAltEndpointsTest) {
  constexpr uint32_t kInterface2Len = static_cast<uint32_t>(
      offsetof(interface_config_t, interface3) - offsetof(interface_config_t, interface2));

  // Switch interface 1 from alt 0 (ep2_1) to alt 1 (ep2_alt1_1) before interface 0 claims it.
  WithUsb([](MockUsb& usb) {
    usb.ExpectEnableEndpoint(ZX_OK, kTestInterface.ep2_alt1_1, {}, true);
    usb.ExpectEnableEndpoint(ZX_OK, kTestInterface.ep2_1, {}, false);
    usb.ExpectControlOut(ZX_OK, kStandardInterfaceOut,
                         fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface), 1, 1,
                         ZX_TIME_INFINITE, std::vector<uint8_t>{});
  });
  driver_test_.RunInDriverContext([](UsbComposite& driver) {
    UsbInterface* intf0 = GetInterface(driver, 0);
    UsbInterface* intf1 = GetInterface(driver, 1);
    ASSERT_NOT_NULL(intf0);
    ASSERT_NOT_NULL(intf1);

    EXPECT_OK(intf1->UsbSetInterface(1, 1));
    EXPECT_OK(intf0->UsbCompositeClaimInterface(&kTestInterface.interface2, kInterface2Len));
  });
  WaitForInterfaceRemoved("ifc-001");

  // Switching claimed interface 1 back to alt 0 must disable ep2_alt1_1 and re-enable ep2_1.
  WithUsb([](MockUsb& usb) {
    usb.ExpectEnableEndpoint(ZX_OK, kTestInterface.ep2_alt1_1, {}, false);
    usb.ExpectEnableEndpoint(ZX_OK, kTestInterface.ep2_1, {}, true);
    usb.ExpectControlOut(ZX_OK, kStandardInterfaceOut,
                         fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface), 0, 1,
                         ZX_TIME_INFINITE, std::vector<uint8_t>{});
  });
  driver_test_.RunInDriverContext([](UsbComposite& driver) {
    UsbInterface* intf0 = GetInterface(driver, 0);
    ASSERT_NOT_NULL(intf0);
    EXPECT_OK(intf0->UsbSetInterface(1, 0));
  });
  WithUsb([](MockUsb& usb) { usb.VerifyAndClear(); });
}

TEST_F(NoAssociationCompositeTest, SetInterfaceTest) {
  // Success
  WithUsb([](MockUsb& usb) {
    usb.ExpectEnableEndpoint(ZX_OK, kTestInterface.ep2_alt1_1, {}, true);
    usb.ExpectEnableEndpoint(ZX_OK, kTestInterface.ep2_1, {}, false);
    usb.ExpectControlOut(ZX_OK, kStandardInterfaceOut,
                         fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface), 1, 1,
                         ZX_TIME_INFINITE, std::vector<uint8_t>{});
  });
  driver_test_.RunInDriverContext([](UsbComposite& driver) {
    UsbInterface* intf1 = GetInterface(driver, 1);
    ASSERT_NOT_NULL(intf1);

    EXPECT_OK(driver.SetInterface(1, 1, intf1));

    // interface_id not found or null caller
    EXPECT_EQ(driver.SetInterface(3, 1, intf1), ZX_ERR_INVALID_ARGS);
    EXPECT_EQ(driver.SetInterface(1, 1, nullptr), ZX_ERR_INVALID_ARGS);
  });
}

TEST_F(NoAssociationCompositeTest, GetAdditionalDescriptorListTest) {
  driver_test_.RunInDriverContext([](UsbComposite& driver) {
    uint8_t desc_list[sizeof(kTestInterface.interface3)];
    size_t actual;
    EXPECT_OK(driver.GetAdditionalDescriptorList(1, desc_list, sizeof(desc_list), &actual));
    EXPECT_EQ(actual, sizeof(desc_list));
    EXPECT_BYTES_EQ(desc_list, &kTestInterface.interface3, actual);
  });
}

TEST_F(NoAssociationCompositeTest, FidlUsbCompositeServiceTest) {
  zx::result composite_client_end =
      driver_test_.Connect<fuchsia_hardware_usb_composite::Service::Device>("ifc-000");
  ASSERT_OK(composite_client_end);
  fidl::SyncClient<fuchsia_hardware_usb_composite::Composite> composite_client(
      std::move(*composite_client_end));

  zx::result usb_client_end =
      driver_test_.Connect<fuchsia_hardware_usb::UsbService::Device>("ifc-000");
  ASSERT_OK(usb_client_end);
  fidl::SyncClient<fuchsia_hardware_usb::Usb> usb_client(std::move(*usb_client_end));

  constexpr size_t kInterface1Len =
      offsetof(interface_config_t, interface2) - offsetof(interface_config_t, interface1);
  constexpr size_t kInterface2Len =
      offsetof(interface_config_t, interface3) - offsetof(interface_config_t, interface2);

  // Claim interface 1 via usb::ClaimAdditionalInterfaces (stopping before interface 2).
  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    constexpr uint8_t kConfigValue = 5;
    const auto* raw = reinterpret_cast<const uint8_t*>(&kTestInterface);
    env.usb().ExpectGetConfiguration(kConfigValue);
    env.usb().ExpectGetConfigurationDescriptorLength(ZX_OK, kConfigValue, sizeof(kTestInterface));
    env.usb().ExpectGetConfigurationDescriptor(
        ZX_OK, kConfigValue, std::vector<uint8_t>(raw, raw + sizeof(kTestInterface)));
  });
  ASSERT_OK(usb::ClaimAdditionalInterfaces(
      usb_client.client_end().borrow(), composite_client.client_end().borrow(),
      [](const usb_interface_info_descriptor_t& intf) { return intf.b_interface_number == 1; }));
  WaitForInterfaceRemoved("ifc-001");

  // ~UsbInterface() must remove ifc-001's composite Service instance from outgoing_ so
  // subsequent connections fail with ZX_ERR_PEER_CLOSED instead of dispatching into a freed object.
  {
    zx::result removed_end =
        driver_test_.Connect<fuchsia_hardware_usb_composite::Service::Device>("ifc-001");
    ASSERT_OK(removed_end);
    fidl::SyncClient<fuchsia_hardware_usb_composite::Composite> removed_client(
        std::move(*removed_end));
    auto res = removed_client->ClaimInterface({2});
    ASSERT_TRUE(res.is_error());
    ASSERT_TRUE(res.error_value().is_framework_error());
    EXPECT_EQ(res.error_value().framework_error().status(), ZX_ERR_PEER_CLOSED);
  }

  // ifc-000 now owns interface 1 and its descriptors (via FIDL Usb.GetDescriptors) include
  // interface2.
  {
    auto desc_res = usb_client->GetDescriptors();
    ASSERT_TRUE(desc_res.is_ok());
    ASSERT_EQ(desc_res->descriptors().size(), kInterface1Len + kInterface2Len);
    EXPECT_BYTES_EQ(desc_res->descriptors().data(), &kTestInterface.interface1,
                    kInterface1Len + kInterface2Len);
  }

  // Re-claiming interface 1 returns ZX_ERR_ALREADY_BOUND; claiming unknown interface 9 returns
  // ZX_ERR_INVALID_ARGS.
  {
    auto res = composite_client->ClaimInterface({1});
    ASSERT_TRUE(res.is_error());
    ASSERT_TRUE(res.error_value().is_domain_error());
    EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_ALREADY_BOUND);
  }
  {
    auto res = composite_client->ClaimInterface({9});
    ASSERT_TRUE(res.is_error());
    ASSERT_TRUE(res.error_value().is_domain_error());
    EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_INVALID_ARGS);
  }

  // Another sibling (ifc-002) cannot claim ifc-000's primary or already-claimed interfaces.
  zx::result sibling_end =
      driver_test_.Connect<fuchsia_hardware_usb_composite::Service::Device>("ifc-002");
  ASSERT_OK(sibling_end);
  fidl::SyncClient<fuchsia_hardware_usb_composite::Composite> sibling_client(
      std::move(*sibling_end));
  for (uint8_t claimed_id : {uint8_t{0}, uint8_t{1}}) {
    auto res = sibling_client->ClaimInterface({claimed_id});
    ASSERT_TRUE(res.is_error());
    ASSERT_TRUE(res.error_value().is_domain_error());
    EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_ALREADY_BOUND);
  }
}

TEST_F(NoAssociationCompositeTest, FidlNonMonotonicClaimKeepsHighestInterfaceIdTest) {
  zx::result composite_end =
      driver_test_.Connect<fuchsia_hardware_usb_composite::Service::Device>("ifc-000");
  ASSERT_OK(composite_end);
  fidl::SyncClient<fuchsia_hardware_usb_composite::Composite> client(std::move(*composite_end));

  // Claim interface 2 first (raising last_interface_id_ to 2), then claim interface 1.
  // last_interface_id_ must stay at 2 so Banjo GetAdditionalDescriptorList remains empty.
  ASSERT_TRUE(client->ClaimInterface({2}).is_ok());
  WaitForInterfaceRemoved("ifc-002");
  ASSERT_TRUE(client->ClaimInterface({1}).is_ok());
  WaitForInterfaceRemoved("ifc-001");

  driver_test_.RunInDriverContext([](UsbComposite& driver) {
    UsbInterface* intf0 = GetInterface(driver, 0);
    ASSERT_NOT_NULL(intf0);
    EXPECT_TRUE(intf0->ContainsInterface(0));
    EXPECT_TRUE(intf0->ContainsInterface(1));
    EXPECT_TRUE(intf0->ContainsInterface(2));
    EXPECT_EQ(intf0->UsbCompositeGetAdditionalDescriptorLength(), 0u);
  });
}

TEST_F(NoAssociationCompositeTest, AccessControlTest) {
  // Connect via FIDL to ifc-000 (interface 0: eps 0x81, 0x02, alt1 0x85, 0x03).
  zx::result client_end = driver_test_.Connect<fuchsia_hardware_usb::UsbService::Device>("ifc-000");
  ASSERT_OK(client_end);
  fidl::SyncClient<fuchsia_hardware_usb::Usb> client(std::move(*client_end));

  // Connecting to ifc-000's own endpoint succeeds; connecting to ifc-001's endpoint (0x82, 0x01)
  // fails with ZX_ERR_INVALID_ARGS.
  {
    auto ep_ok = fidl::CreateEndpoints<fuchsia_hardware_usb_endpoint::Endpoint>();
    ASSERT_OK(ep_ok);
    EXPECT_TRUE(client->ConnectToEndpoint({0x81, std::move(ep_ok->server)}).is_ok());

    auto ep_alt_ok = fidl::CreateEndpoints<fuchsia_hardware_usb_endpoint::Endpoint>();
    ASSERT_OK(ep_alt_ok);
    EXPECT_TRUE(client->ConnectToEndpoint({0x85, std::move(ep_alt_ok->server)}).is_ok());

    for (uint8_t bad_ep :
         {uint8_t{0x00}, uint8_t{0x80}, uint8_t{0x82}, uint8_t{0x01}, uint8_t{0x91}}) {
      auto ep_bad = fidl::CreateEndpoints<fuchsia_hardware_usb_endpoint::Endpoint>();
      ASSERT_OK(ep_bad);
      auto res = client->ConnectToEndpoint({bad_ep, std::move(ep_bad->server)});
      ASSERT_TRUE(res.is_error());
      ASSERT_TRUE(res.error_value().is_domain_error());
      EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_INVALID_ARGS);
    }
  }

  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    EXPECT_EQ(env.fidl_usb().TakeConnectedEndpoints(), (std::vector<uint8_t>{0x81, 0x85}));
  });

  // FIDL SetInterface for owned interface 0 succeeds through UsbComposite::SetInterface; foreign
  // interface 1 is rejected.
  {
    WithUsb([](MockUsb& usb) {
      usb.ExpectEnableEndpoint(ZX_OK, kTestInterface.ep1_2, {}, false);
      usb.ExpectEnableEndpoint(ZX_OK, kTestInterface.ep1_alt1_2, {}, true);
      usb.ExpectEnableEndpoint(ZX_OK, kTestInterface.ep1_1, {}, false);
      usb.ExpectEnableEndpoint(ZX_OK, kTestInterface.ep1_alt1_1, {}, true);
      usb.ExpectControlOut(ZX_OK, kStandardInterfaceOut,
                           fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface), 1, 0,
                           ZX_TIME_INFINITE, std::vector<uint8_t>{});
    });
    EXPECT_TRUE(client->SetInterface({0, 1}).is_ok());

    auto res = client->SetInterface({1, 1});
    ASSERT_TRUE(res.is_error());
    ASSERT_TRUE(res.error_value().is_domain_error());
    EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_INVALID_ARGS);
  }

  auto expect_rejected = [](UsbInterface* intf, usb_request_t req,
                            zx_status_t expected_status = ZX_ERR_INVALID_ARGS) {
    struct CallbackCtx {
      bool callback_called = false;
      zx_status_t expected_status;
    } ctx{.expected_status = expected_status};
    usb_request_complete_callback_t cb = {
        .callback = [](void* raw_ctx, usb_request_t* request) {
          auto* cb_ctx = static_cast<CallbackCtx*>(raw_ctx);
          EXPECT_EQ(request->response.status, cb_ctx->expected_status);
          cb_ctx->callback_called = true;
        },
        .ctx = &ctx,
    };
    intf->UsbRequestQueue(&req, &cb);
    EXPECT_TRUE(ctx.callback_called);
  };

  // Banjo cross-interface checks on ifc-000.
  driver_test_.RunInDriverContext([&](UsbComposite& driver) {
    UsbInterface* intf0 = GetInterface(driver, 0);
    ASSERT_NOT_NULL(intf0);

    // Composite SetInterface rejects mismatched caller identity under the composite lock.
    EXPECT_EQ(driver.SetInterface(1, 1, intf0), ZX_ERR_INVALID_ARGS);

    // 0x82 belongs to interface 1, not interface 0.
    expect_rejected(intf0, {.header = {.ep_address = 0x82}});

    EXPECT_EQ(intf0->UsbCancelAll(0x82), ZX_ERR_INVALID_ARGS);
    EXPECT_EQ(intf0->UsbResetEndpoint(0x82), ZX_ERR_INVALID_ARGS);
    EXPECT_EQ(intf0->UsbGetMaxTransferSize(0x82), 0u);
    EXPECT_EQ(intf0->UsbSetInterface(1, 1), ZX_ERR_INVALID_ARGS);
    EXPECT_EQ(intf0->UsbControlOut(kStandardEndpointOut, 0, 0, 0x82, ZX_TIME_INFINITE, nullptr, 0),
              ZX_ERR_INVALID_ARGS);
    size_t actual = 0;
    EXPECT_EQ(
        intf0->UsbControlIn(kStandardInterfaceIn, 0, 0, 1, ZX_TIME_INFINITE, nullptr, 0, &actual),
        ZX_ERR_INVALID_ARGS);
  });

  // Legitimately claiming interface 1 transfers ownership from ifc-001 to ifc-000 and immediately
  // revokes ifc-001's access.
  constexpr uint32_t kInterface2Len = static_cast<uint32_t>(
      offsetof(interface_config_t, interface3) - offsetof(interface_config_t, interface2));
  WithUsb([](MockUsb& usb) {
    usb.ExpectControlOut(ZX_OK, kClassInterfaceOut, 1, 0, 1, ZX_TIME_INFINITE,
                         std::vector<uint8_t>{});
    usb.ExpectControlIn(ZX_OK, kStandardEndpointIn,
                        fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus), 0, 0x82,
                        ZX_TIME_INFINITE, std::vector<uint8_t>{});
  });
  driver_test_.RunInDriverContext([&](UsbComposite& driver) {
    UsbInterface* intf0 = GetInterface(driver, 0);
    UsbInterface* intf1 = GetInterface(driver, 1);
    ASSERT_NOT_NULL(intf0);
    ASSERT_NOT_NULL(intf1);

    EXPECT_OK(intf0->UsbCompositeClaimInterface(&kTestInterface.interface2, kInterface2Len));
    EXPECT_TRUE(intf0->ContainsInterface(1));
    EXPECT_TRUE(intf0->ContainsEndpoint(0x82));
    EXPECT_TRUE(intf0->ContainsEndpoint(0x01));

    // Ownership transfer allows control transfers targeting claimed interface 1 and endpoint 0x82.
    EXPECT_OK(intf0->UsbControlOut(kClassInterfaceOut, 1, 0, 1, ZX_TIME_INFINITE, nullptr, 0));
    size_t claimed_actual = 0;
    EXPECT_OK(intf0->UsbControlIn(kStandardEndpointIn,
                                  fidl::ToUnderlying(fdescriptor::StandardRequest::kGetStatus), 0,
                                  0x82, ZX_TIME_INFINITE, nullptr, 0, &claimed_actual));

    // ifc-001 has been marked for removal and immediately loses access to interface 1 and EP0.
    EXPECT_FALSE(intf1->ContainsInterface(1));
    EXPECT_FALSE(intf1->ContainsEndpoint(0x82));
    expect_rejected(intf1, {.header = {.ep_address = 0x82}}, ZX_ERR_IO_NOT_PRESENT);
    expect_rejected(intf1, {.header = {.ep_address = 0x00}}, ZX_ERR_IO_NOT_PRESENT);
    expect_rejected(intf1, {.header = {.ep_address = 0x82}, .reset = true, .reset_address = 0x82},
                    ZX_ERR_IO_NOT_PRESENT);
    expect_rejected(intf1, {.header = {.ep_address = 0x82}, .reset = true, .reset_address = 0x00},
                    ZX_ERR_IO_NOT_PRESENT);
    EXPECT_EQ(intf1->UsbSetInterface(1, 1), ZX_ERR_IO_NOT_PRESENT);
    EXPECT_EQ(intf1->UsbCancelAll(0x82), ZX_ERR_IO_NOT_PRESENT);
    EXPECT_EQ(intf1->UsbResetEndpoint(0x82), ZX_ERR_IO_NOT_PRESENT);
    EXPECT_EQ(intf1->UsbResetEndpoint(0x00), ZX_ERR_IO_NOT_PRESENT);
    EXPECT_EQ(intf1->UsbGetMaxTransferSize(0x82), 0u);
    EXPECT_EQ(intf1->UsbGetMaxTransferSize(0x00), 0u);
    EXPECT_EQ(intf1->UsbControlOut(kClassInterfaceOut, 1, 0, 1, ZX_TIME_INFINITE, nullptr, 0),
              ZX_ERR_IO_NOT_PRESENT);
    EXPECT_EQ(
        intf1->UsbControlOut(kStandardDeviceOut,
                             fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration), 1,
                             0, ZX_TIME_INFINITE, nullptr, 0),
        ZX_ERR_IO_NOT_PRESENT);
    size_t actual = 0;
    EXPECT_EQ(
        intf1->UsbControlIn(kStandardInterfaceIn, 0, 0, 1, ZX_TIME_INFINITE, nullptr, 0, &actual),
        ZX_ERR_IO_NOT_PRESENT);
    EXPECT_EQ(intf1->UsbControlIn(kStandardDeviceIn,
                                  fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor),
                                  0x0100, 0, ZX_TIME_INFINITE, nullptr, 0, &actual),
              ZX_ERR_IO_NOT_PRESENT);

    // Direct composite calls from the revoked interface cannot reconfigure the new owner or
    // claim and orphan another active interface.
    EXPECT_EQ(driver.SetInterface(1, 1, intf1), ZX_ERR_IO_NOT_PRESENT);
    EXPECT_EQ(driver.ClaimInterface(2, intf1, &kTestInterface.interface3,
                                    sizeof(kTestInterface.interface3)),
              ZX_ERR_IO_NOT_PRESENT);
    UsbInterface* intf2 = GetInterface(driver, 2);
    ASSERT_NOT_NULL(intf2);

    // Another sibling cannot claim ifc-000's primary interface after ifc-000 has claimed
    // interface 1, which would tear down ifc-000 and orphan interface 1.
    constexpr uint32_t kInterface1Len = static_cast<uint32_t>(
        offsetof(interface_config_t, interface2) - offsetof(interface_config_t, interface1));
    EXPECT_EQ(intf2->UsbCompositeClaimInterface(&kTestInterface.interface1, kInterface1Len),
              ZX_ERR_ALREADY_BOUND);
    EXPECT_TRUE(intf0->ContainsInterface(0));
    EXPECT_TRUE(intf0->ContainsInterface(1));
  });
  WaitForInterfaceRemoved("ifc-001");

  // Switching alt setting on the newly claimed interface 1 via ifc-000 properly disables alt-0
  // endpoint 0x82 and enables alt-1 endpoint 0x01.
  WithUsb([](MockUsb& usb) {
    usb.ExpectEnableEndpoint(ZX_OK, kTestInterface.ep2_alt1_1, {}, true);
    usb.ExpectEnableEndpoint(ZX_OK, kTestInterface.ep2_1, {}, false);
    usb.ExpectControlOut(ZX_OK, kStandardInterfaceOut,
                         fidl::ToUnderlying(fdescriptor::StandardRequest::kSetInterface), 1, 1,
                         ZX_TIME_INFINITE, std::vector<uint8_t>{});
  });
  EXPECT_TRUE(client->SetInterface({1, 1}).is_ok());
}

constexpr struct assoc_config_t {
  usb_configuration_descriptor_t config;
  usb_interface_assoc_descriptor_t association;
  usb_interface_descriptor_t interface1;
  usb_endpoint_descriptor_t ep1_1;
  usb_ss_ep_comp_descriptor_t ss_companion1;
  usb_endpoint_descriptor_t ep1_2;
  usb_ss_ep_comp_descriptor_t ss_companion2;
  usb_interface_descriptor_t alt1_interface1;
  usb_endpoint_descriptor_t ep1_alt1_1;
  usb_endpoint_descriptor_t ep1_alt1_2;
  usb_interface_descriptor_t alt1_interface2;
  usb_interface_descriptor_t interface2;
  usb_endpoint_descriptor_t ep2_1;
  usb_interface_descriptor_t alt2_interface1;
  usb_endpoint_descriptor_t ep2_alt1_1;
  usb_interface_descriptor_t interface3;
} kTestAssociation = {
    .config = {
        .b_length = sizeof(usb_configuration_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration),
        .w_total_length = sizeof(assoc_config_t),
        .b_num_interfaces = 3,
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
        .b_interface_count = 2,
        .b_function_class = 5,
        .b_function_sub_class = 3,
        .b_function_protocol = 2,
        .i_function = 1,
    },
    .interface1 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 0,
        .b_alternate_setting = 0,
        .b_num_endpoints = 2,
        .b_interface_class = 8,
        .b_interface_sub_class = 6,
        .b_interface_protocol = 80,
        .i_interface = 0,
    },
    .ep1_1 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 0x81,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .ss_companion1 = {
        .b_length = sizeof(usb_ss_ep_comp_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kSsEpCompanion),
        .b_max_burst = 3,
        .bm_attributes = 0,
        .w_bytes_per_interval = 0,
    },
    .ep1_2 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 2,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .ss_companion2 = {
        .b_length = sizeof(usb_ss_ep_comp_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kSsEpCompanion),
        .b_max_burst = 3,
        .bm_attributes = 0,
        .w_bytes_per_interval = 0,
    },
    .alt1_interface1 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 0,
        .b_alternate_setting = 1,
        .b_num_endpoints = 2,
        .b_interface_class = 8,
        .b_interface_sub_class = 6,
        .b_interface_protocol = 80,
        .i_interface = 0,
    },
    .ep1_alt1_1 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 0x85,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .ep1_alt1_2 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 3,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .alt1_interface2 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 0,
        .b_alternate_setting = 2,
        .b_num_endpoints = 0,
        .b_interface_class = 8,
        .b_interface_sub_class = 6,
        .b_interface_protocol = 80,
        .i_interface = 0,
    },
    .interface2 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 1,
        .b_alternate_setting = 0,
        .b_num_endpoints = 1,
        .b_interface_class = 5,
        .b_interface_sub_class = 7,
        .b_interface_protocol = 8,
        .i_interface = 0,
    },
    .ep2_1 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 0x82,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .alt2_interface1 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 1,
        .b_alternate_setting = 1,
        .b_num_endpoints = 1,
        .b_interface_class = 5,
        .b_interface_sub_class = 7,
        .b_interface_protocol = 8,
        .i_interface = 0,
    },
    .ep2_alt1_1 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 0x1,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .interface3 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 2,
        .b_alternate_setting = 0,
        .b_num_endpoints = 0,
        .b_interface_class = 12,
        .b_interface_sub_class = 3,
        .b_interface_protocol = 6,
        .i_interface = 0,
    },
};

// AssociationCompositeTest tests UsbComposite's ability to process interface descriptors
// that have association descriptors.
using AssociationCompositeTest = UsbCompositeTest<&kTestAssociation>;

template <>
void AssociationCompositeTest::ExpectConfigureEndpoints(MockUsb& usb) {
  usb.ExpectEnableEndpoint(ZX_OK, kTestAssociation.ep1_2, kTestAssociation.ss_companion2, true);
  usb.ExpectEnableEndpoint(ZX_OK, kTestAssociation.ep1_1, kTestAssociation.ss_companion1, true);
  usb.ExpectEnableEndpoint(ZX_OK, kTestAssociation.ep2_1, {}, true);
}

TEST_F(AssociationCompositeTest, InitTest) {
  InitTest(std::vector<init_test_expected_values_t>{
      init_test_expected_values_t{
          .name = "asc-000",
          .length = reinterpret_cast<uintptr_t>(&kTestAssociation.interface3) -
                    reinterpret_cast<uintptr_t>(&kTestAssociation.association),
          .start = reinterpret_cast<const uint8_t*>(&kTestAssociation.association),
      },
      init_test_expected_values_t{
          .name = "ifc-002",
          .length = sizeof(kTestAssociation.interface3),
          .start = reinterpret_cast<const uint8_t*>(&kTestAssociation.interface3),
      },
  });
}

TEST_F(AssociationCompositeTest, AccessControlAndIadClaimTest) {
  // Interfaces belonging to an IAD cannot be claimed by another interface.
  driver_test_.RunInDriverContext([](UsbComposite& driver) {
    UsbInterface* asc0 = GetInterface(driver, 0);
    UsbInterface* intf2 = GetInterface(driver, 2);
    ASSERT_NOT_NULL(asc0);
    ASSERT_NOT_NULL(intf2);

    // asc-000 owns interfaces 0 and 1 and their endpoints, but not interface 2.
    EXPECT_TRUE(asc0->ContainsInterface(0));
    EXPECT_TRUE(asc0->ContainsInterface(1));
    EXPECT_FALSE(asc0->ContainsInterface(2));
    EXPECT_TRUE(asc0->ContainsEndpoint(0x81));
    EXPECT_TRUE(asc0->ContainsEndpoint(0x02));
    EXPECT_TRUE(asc0->ContainsEndpoint(0x85));
    EXPECT_TRUE(asc0->ContainsEndpoint(0x03));
    EXPECT_TRUE(asc0->ContainsEndpoint(0x82));
    EXPECT_TRUE(asc0->ContainsEndpoint(0x01));

    // ifc-002 cannot claim interface 0 or 1 from asc-000.
    constexpr uint32_t kInterface1Len = static_cast<uint32_t>(offsetof(assoc_config_t, interface2) -
                                                              offsetof(assoc_config_t, interface1));
    constexpr uint32_t kInterface2Len = static_cast<uint32_t>(offsetof(assoc_config_t, interface3) -
                                                              offsetof(assoc_config_t, interface2));
    EXPECT_EQ(intf2->UsbCompositeClaimInterface(&kTestAssociation.interface1, kInterface1Len),
              ZX_ERR_ALREADY_BOUND);
    EXPECT_EQ(intf2->UsbCompositeClaimInterface(&kTestAssociation.interface2, kInterface2Len),
              ZX_ERR_ALREADY_BOUND);
  });

  // Same isolation holds over FIDL composite Service: ifc-002 cannot claim IAD-owned interfaces
  // 0 or 1, and asc-000 cannot re-claim its own IAD-owned interfaces.
  zx::result ifc2_end =
      driver_test_.Connect<fuchsia_hardware_usb_composite::Service::Device>("ifc-002");
  ASSERT_OK(ifc2_end);
  fidl::SyncClient<fuchsia_hardware_usb_composite::Composite> ifc2_client(std::move(*ifc2_end));
  for (uint8_t iad_intf : {uint8_t{0}, uint8_t{1}}) {
    auto res = ifc2_client->ClaimInterface({iad_intf});
    ASSERT_TRUE(res.is_error());
    ASSERT_TRUE(res.error_value().is_domain_error());
    EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_ALREADY_BOUND);
  }

  zx::result asc0_end =
      driver_test_.Connect<fuchsia_hardware_usb_composite::Service::Device>("asc-000");
  ASSERT_OK(asc0_end);
  fidl::SyncClient<fuchsia_hardware_usb_composite::Composite> asc0_client(std::move(*asc0_end));
  {
    auto res = asc0_client->ClaimInterface({0});
    ASSERT_TRUE(res.is_error());
    ASSERT_TRUE(res.error_value().is_domain_error());
    EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_ALREADY_BOUND);
  }
}

constexpr struct two_assoc_config_t {
  usb_configuration_descriptor_t config;
  usb_interface_assoc_descriptor_t association1;
  usb_interface_descriptor_t interface1;
  usb_endpoint_descriptor_t ep1_1;
  usb_ss_ep_comp_descriptor_t ss_companion1;
  usb_endpoint_descriptor_t ep1_2;
  usb_ss_ep_comp_descriptor_t ss_companion2;
  usb_interface_descriptor_t alt1_interface1;
  usb_endpoint_descriptor_t ep1_alt1_1;
  usb_endpoint_descriptor_t ep1_alt1_2;
  usb_interface_descriptor_t alt1_interface2;
  usb_interface_descriptor_t interface2;
  usb_endpoint_descriptor_t ep2_1;
  usb_interface_descriptor_t alt2_interface1;
  usb_endpoint_descriptor_t ep2_alt1_1;
  usb_interface_assoc_descriptor_t association2;
  usb_interface_descriptor_t interface3;
} kTestTwoAssociation = {
    .config = {
        .b_length = sizeof(usb_configuration_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration),
        .w_total_length = sizeof(two_assoc_config_t),
        .b_num_interfaces = 3,
        .b_configuration_value = 0,
        .i_configuration = 0,
        .bm_attributes =
            fdescriptor::kConfigurationReserved7 | fdescriptor::kConfigurationSelfPowered,
        .b_max_power = 4,
    },
    .association1 = {
        .b_length = sizeof(usb_interface_assoc_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterfaceAssociation),
        .b_first_interface = 0,
        .b_interface_count = 2,
        .b_function_class = 5,
        .b_function_sub_class = 3,
        .b_function_protocol = 2,
        .i_function = 1,
    },
    .interface1 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 0,
        .b_alternate_setting = 0,
        .b_num_endpoints = 2,
        .b_interface_class = 8,
        .b_interface_sub_class = 6,
        .b_interface_protocol = 80,
        .i_interface = 0,
    },
    .ep1_1 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 0x81,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .ss_companion1 = {
        .b_length = sizeof(usb_ss_ep_comp_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kSsEpCompanion),
        .b_max_burst = 3,
        .bm_attributes = 0,
        .w_bytes_per_interval = 0,
    },
    .ep1_2 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 2,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .ss_companion2 = {
        .b_length = sizeof(usb_ss_ep_comp_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kSsEpCompanion),
        .b_max_burst = 3,
        .bm_attributes = 0,
        .w_bytes_per_interval = 0,
    },
    .alt1_interface1 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 0,
        .b_alternate_setting = 1,
        .b_num_endpoints = 2,
        .b_interface_class = 8,
        .b_interface_sub_class = 6,
        .b_interface_protocol = 80,
        .i_interface = 0,
    },
    .ep1_alt1_1 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 0x85,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .ep1_alt1_2 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 3,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .alt1_interface2 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 0,
        .b_alternate_setting = 2,
        .b_num_endpoints = 0,
        .b_interface_class = 8,
        .b_interface_sub_class = 6,
        .b_interface_protocol = 80,
        .i_interface = 0,
    },
    .interface2 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 1,
        .b_alternate_setting = 0,
        .b_num_endpoints = 1,
        .b_interface_class = 5,
        .b_interface_sub_class = 7,
        .b_interface_protocol = 8,
        .i_interface = 0,
    },
    .ep2_1 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 0x82,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .alt2_interface1 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 1,
        .b_alternate_setting = 1,
        .b_num_endpoints = 1,
        .b_interface_class = 5,
        .b_interface_sub_class = 7,
        .b_interface_protocol = 8,
        .i_interface = 0,
    },
    .ep2_alt1_1 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 0x1,
        .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
        .w_max_packet_size = 1024,
        .b_interval = 0,
    },
    .association2 = {
        .b_length = sizeof(usb_interface_assoc_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterfaceAssociation),
        .b_first_interface = 2,
        .b_interface_count = 1,
        .b_function_class = 5,
        .b_function_sub_class = 3,
        .b_function_protocol = 2,
        .i_function = 1,
    },
    .interface3 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 2,
        .b_alternate_setting = 0,
        .b_num_endpoints = 0,
        .b_interface_class = 12,
        .b_interface_sub_class = 3,
        .b_interface_protocol = 6,
        .i_interface = 0,
    },
};

// TwoAssociationCompositeTest tests UsbComposite's ability to process interface descriptors
// that have consecutive association descriptors.
using TwoAssociationCompositeTest = UsbCompositeTest<&kTestTwoAssociation>;

template <>
void TwoAssociationCompositeTest::ExpectConfigureEndpoints(MockUsb& usb) {
  usb.ExpectEnableEndpoint(ZX_OK, kTestTwoAssociation.ep1_2, kTestTwoAssociation.ss_companion2,
                           true);
  usb.ExpectEnableEndpoint(ZX_OK, kTestTwoAssociation.ep1_1, kTestTwoAssociation.ss_companion1,
                           true);
  usb.ExpectEnableEndpoint(ZX_OK, kTestTwoAssociation.ep2_1, {}, true);
}

TEST_F(TwoAssociationCompositeTest, InitTest) {
  InitTest(std::vector<init_test_expected_values_t>{
      init_test_expected_values_t{
          .name = "asc-000",
          .length = reinterpret_cast<uintptr_t>(&kTestTwoAssociation.association2) -
                    reinterpret_cast<uintptr_t>(&kTestTwoAssociation.association1),
          .start = reinterpret_cast<const uint8_t*>(&kTestTwoAssociation.association1),
      },
      init_test_expected_values_t{
          .name = "asc-002",
          .length =
              sizeof(kTestTwoAssociation.association2) + sizeof(kTestTwoAssociation.interface3),
          .start = reinterpret_cast<const uint8_t*>(&kTestTwoAssociation.association2),
      },
  });
}

constexpr struct __PACKED truncated_assoc_config_t {
  usb_configuration_descriptor_t config;
  uint8_t truncated_association[2];
  usb_interface_descriptor_t interface1;
} kTestTruncatedAssociation = {
    .config = {
        .b_length = sizeof(usb_configuration_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration),
        .w_total_length = sizeof(truncated_assoc_config_t),
        .b_num_interfaces = 1,
        .b_configuration_value = 0,
        .i_configuration = 0,
        .bm_attributes =
            fdescriptor::kConfigurationReserved7 | fdescriptor::kConfigurationSelfPowered,
        .b_max_power = 4,
    },
    .truncated_association = {
        2,
        fidl::ToUnderlying(fdescriptor::DescriptorType::kInterfaceAssociation),
    },
    .interface1 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 0,
        .b_alternate_setting = 0,
        .b_num_endpoints = 0,
        .b_interface_class = 8,
        .b_interface_sub_class = 6,
        .b_interface_protocol = 80,
        .i_interface = 0,
    },
};

using TruncatedAssociationCompositeTest = UsbCompositeTest<&kTestTruncatedAssociation>;

template <>
void TruncatedAssociationCompositeTest::ExpectConfigureEndpoints(MockUsb& usb) {}

TEST_F(TruncatedAssociationCompositeTest, InitTest) {
  // The association descriptor's b_length (2) is smaller than
  // sizeof(usb_interface_assoc_descriptor_t), so descriptor parsing stops there and no
  // interfaces (including interface1) are published as children.
  InitTest(std::vector<init_test_expected_values_t>{});
}

constexpr struct __PACKED extended_assoc_config_t {
  usb_configuration_descriptor_t config;
  usb_interface_assoc_descriptor_t association;
  uint8_t association_extra[2];
  usb_interface_descriptor_t interface1;
  usb_interface_descriptor_t interface2;
} kTestExtendedAssociation = {
    .config = {
        .b_length = sizeof(usb_configuration_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration),
        .w_total_length = sizeof(extended_assoc_config_t),
        .b_num_interfaces = 2,
        .b_configuration_value = 0,
        .i_configuration = 0,
        .bm_attributes =
            fdescriptor::kConfigurationReserved7 | fdescriptor::kConfigurationSelfPowered,
        .b_max_power = 4,
    },
    .association = {
        .b_length = sizeof(usb_interface_assoc_descriptor_t) + 2,
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterfaceAssociation),
        .b_first_interface = 0,
        .b_interface_count = 1,
        .b_function_class = 5,
        .b_function_sub_class = 3,
        .b_function_protocol = 2,
        .i_function = 1,
    },
    .association_extra = {0xaa, 0xbb},
    .interface1 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 0,
        .b_alternate_setting = 0,
        .b_num_endpoints = 0,
        .b_interface_class = 8,
        .b_interface_sub_class = 6,
        .b_interface_protocol = 80,
        .i_interface = 0,
    },
    .interface2 = {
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

using ExtendedAssociationCompositeTest = UsbCompositeTest<&kTestExtendedAssociation>;

template <>
void ExtendedAssociationCompositeTest::ExpectConfigureEndpoints(MockUsb& usb) {}

TEST_F(ExtendedAssociationCompositeTest, InitTest) {
  InitTest(std::vector<init_test_expected_values_t>{
      init_test_expected_values_t{
          .name = "asc-000",
          .length = reinterpret_cast<uintptr_t>(&kTestExtendedAssociation.interface2) -
                    reinterpret_cast<uintptr_t>(&kTestExtendedAssociation.association),
          .start = reinterpret_cast<const uint8_t*>(&kTestExtendedAssociation.association),
      },
      init_test_expected_values_t{
          .name = "ifc-001",
          .length = sizeof(kTestExtendedAssociation.interface2),
          .start = reinterpret_cast<const uint8_t*>(&kTestExtendedAssociation.interface2),
      },
  });
}

constexpr struct interface_followed_by_iad_config_t {
  usb_configuration_descriptor_t config;
  usb_interface_descriptor_t interface0;
  usb_interface_descriptor_t interface1;
  usb_endpoint_descriptor_t ep1;
  usb_interface_assoc_descriptor_t association;
  usb_interface_descriptor_t interface2;
  usb_endpoint_descriptor_t ep2;
} kTestInterfaceFollowedByIad = {
    .config = {
        .b_length = sizeof(usb_configuration_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration),
        .w_total_length = sizeof(interface_followed_by_iad_config_t),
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
    .interface1 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 1,
        .b_alternate_setting = 0,
        .b_num_endpoints = 1,
        .b_interface_class = 10,
        .b_interface_sub_class = 0,
        .b_interface_protocol = 0,
        .i_interface = 0,
    },
    .ep1 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 0x82,
        .bm_attributes = 2,
        .w_max_packet_size = 512,
        .b_interval = 0,
    },
    .association = {
        .b_length = sizeof(usb_interface_assoc_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterfaceAssociation),
        .b_first_interface = 2,
        .b_interface_count = 1,
        .b_function_class = 1,
        .b_function_sub_class = 0,
        .b_function_protocol = 0,
        .i_function = 0,
    },
    .interface2 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = 2,
        .b_alternate_setting = 0,
        .b_num_endpoints = 1,
        .b_interface_class = 1,
        .b_interface_sub_class = 0,
        .b_interface_protocol = 0,
        .i_interface = 0,
    },
    .ep2 = {
        .b_length = sizeof(usb_endpoint_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
        .b_endpoint_address = 0x83,
        .bm_attributes = 2,
        .w_max_packet_size = 512,
        .b_interval = 0,
    },
};

using InterfaceFollowedByIadCompositeTest = UsbCompositeTest<&kTestInterfaceFollowedByIad>;

template <>
void InterfaceFollowedByIadCompositeTest::ExpectConfigureEndpoints(MockUsb& usb) {
  usb.ExpectEnableEndpoint(ZX_OK, kTestInterfaceFollowedByIad.ep1, {}, true);
  usb.ExpectEnableEndpoint(ZX_OK, kTestInterfaceFollowedByIad.ep2, {}, true);
}

TEST_F(InterfaceFollowedByIadCompositeTest, TrailingIadClaimValidationTest) {
  constexpr uint32_t kInterface1ExactLen =
      static_cast<uint32_t>(offsetof(interface_followed_by_iad_config_t, association) -
                            offsetof(interface_followed_by_iad_config_t, interface1));
  constexpr uint32_t kInterface1WithTrailingIadLen =
      static_cast<uint32_t>(offsetof(interface_followed_by_iad_config_t, interface2) -
                            offsetof(interface_followed_by_iad_config_t, interface1));
  constexpr uint32_t kInterface1WithSiblingLen =
      static_cast<uint32_t>(sizeof(interface_followed_by_iad_config_t) -
                            offsetof(interface_followed_by_iad_config_t, interface1));

  driver_test_.RunInDriverContext([](UsbComposite& driver) {
    UsbInterface* intf0 = GetInterface(driver, 0);
    ASSERT_NOT_NULL(intf0);
    const size_t initial_len = intf0->UsbGetDescriptorsLength();
    EXPECT_EQ(initial_len, sizeof(kTestInterfaceFollowedByIad.interface0));

    // Trailing bytes - including sibling interfaces, truncated descriptors, or a following IAD
    // header - are rejected.
    EXPECT_EQ(intf0->UsbCompositeClaimInterface(&kTestInterfaceFollowedByIad.interface1,
                                                kInterface1WithSiblingLen),
              ZX_ERR_INVALID_ARGS);
    EXPECT_EQ(intf0->UsbCompositeClaimInterface(&kTestInterfaceFollowedByIad.interface1,
                                                kInterface1ExactLen + 1),
              ZX_ERR_INVALID_ARGS);
    EXPECT_EQ(intf0->UsbCompositeClaimInterface(&kTestInterfaceFollowedByIad.interface1,
                                                kInterface1WithTrailingIadLen),
              ZX_ERR_INVALID_ARGS);
    EXPECT_FALSE(intf0->ContainsInterface(1));
    EXPECT_NOT_NULL(GetInterface(driver, 1));

    // usb_claim_additional_interfaces() stops before the following IAD and succeeds with exact
    // length validation.
    usb_composite_protocol_ops_t comp_ops = {
        .get_additional_descriptor_length = [](void* ctx) -> size_t {
          return static_cast<UsbInterface*>(ctx)->UsbCompositeGetAdditionalDescriptorLength();
        },
        .get_additional_descriptor_list = [](void* ctx, uint8_t* out_desc_list, size_t desc_count,
                                             size_t* out_desc_actual) -> zx_status_t {
          return static_cast<UsbInterface*>(ctx)->UsbCompositeGetAdditionalDescriptorList(
              out_desc_list, desc_count, out_desc_actual);
        },
        .claim_interface = [](void* ctx, const usb_interface_descriptor_t* desc,
                              uint32_t length) -> zx_status_t {
          return static_cast<UsbInterface*>(ctx)->UsbCompositeClaimInterface(desc, length);
        },
    };
    usb_composite_protocol_t comp = {.ops = &comp_ops, .ctx = intf0};
    auto want_intf1 = [](usb_interface_descriptor_t* desc, void*) -> bool {
      return desc->b_interface_number == 1;
    };
    EXPECT_OK(usb_claim_additional_interfaces(&comp, want_intf1, nullptr));
    EXPECT_TRUE(intf0->ContainsInterface(1));
    EXPECT_TRUE(intf0->ContainsEndpoint(0x82));
    EXPECT_FALSE(intf0->ContainsInterface(2));
    EXPECT_FALSE(intf0->ContainsEndpoint(0x83));
    EXPECT_EQ(intf0->UsbGetDescriptorsLength(), initial_len + kInterface1ExactLen);
  });
  WaitForInterfaceRemoved("ifc-001");
}

constexpr struct max_interface_id_config_t {
  usb_configuration_descriptor_t config;
  usb_interface_descriptor_t interface0;
  usb_interface_descriptor_t interface255;
} kTestMaxInterfaceId = {
    .config = {
        .b_length = sizeof(usb_configuration_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kConfiguration),
        .w_total_length = sizeof(max_interface_id_config_t),
        .b_num_interfaces = 2,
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
    .interface255 = {
        .b_length = sizeof(usb_interface_descriptor_t),
        .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
        .b_interface_number = UINT8_MAX,
        .b_alternate_setting = 0,
        .b_num_endpoints = 0,
        .b_interface_class = 10,
        .b_interface_sub_class = 0,
        .b_interface_protocol = 0,
        .i_interface = 0,
    },
};

using MaxInterfaceIdCompositeTest = UsbCompositeTest<&kTestMaxInterfaceId>;

template <>
void MaxInterfaceIdCompositeTest::ExpectConfigureEndpoints(MockUsb& usb) {}

TEST_F(MaxInterfaceIdCompositeTest, ClaimInterface255Test) {
  driver_test_.RunInDriverContext([](UsbComposite& driver) {
    UsbInterface* intf0 = GetInterface(driver, 0);
    UsbInterface* intf255 = GetInterface(driver, UINT8_MAX);
    ASSERT_NOT_NULL(intf0);
    ASSERT_NOT_NULL(intf255);

    EXPECT_OK(intf0->UsbCompositeClaimInterface(&kTestMaxInterfaceId.interface255,
                                                sizeof(kTestMaxInterfaceId.interface255)));
    EXPECT_TRUE(intf0->ContainsInterface(UINT8_MAX));
    EXPECT_FALSE(intf255->ContainsInterface(UINT8_MAX));
  });
  WaitForInterfaceRemoved("ifc-255");
}

TEST_F(MaxInterfaceIdCompositeTest, FidlClaimInterface255Test) {
  zx::result composite_end =
      driver_test_.Connect<fuchsia_hardware_usb_composite::Service::Device>("ifc-000");
  ASSERT_OK(composite_end);
  fidl::SyncClient<fuchsia_hardware_usb_composite::Composite> client(std::move(*composite_end));

  zx::result usb_end = driver_test_.Connect<fuchsia_hardware_usb::UsbService::Device>("ifc-000");
  ASSERT_OK(usb_end);
  fidl::SyncClient<fuchsia_hardware_usb::Usb> usb_client(std::move(*usb_end));

  ASSERT_TRUE(client->ClaimInterface({UINT8_MAX}).is_ok());
  WaitForInterfaceRemoved("ifc-255");

  auto desc_res = usb_client->GetDescriptors();
  ASSERT_TRUE(desc_res.is_ok());
  constexpr size_t kExpectedLen =
      sizeof(kTestMaxInterfaceId.interface0) + sizeof(kTestMaxInterfaceId.interface255);
  ASSERT_EQ(desc_res->descriptors().size(), kExpectedLen);
  EXPECT_BYTES_EQ(desc_res->descriptors().data(), &kTestMaxInterfaceId.interface0, kExpectedLen);

  // Re-claiming UINT8_MAX fails with ZX_ERR_ALREADY_BOUND and Banjo additional descriptor length
  // stays 0 without wraparound.
  auto dup_res = client->ClaimInterface({UINT8_MAX});
  ASSERT_TRUE(dup_res.is_error());
  ASSERT_TRUE(dup_res.error_value().is_domain_error());
  EXPECT_EQ(dup_res.error_value().domain_error(), ZX_ERR_ALREADY_BOUND);
  driver_test_.RunInDriverContext([](UsbComposite& driver) {
    UsbInterface* intf0 = GetInterface(driver, 0);
    ASSERT_NOT_NULL(intf0);
    EXPECT_EQ(intf0->UsbCompositeGetAdditionalDescriptorLength(), 0u);
  });
}

}  // namespace usb_composite
