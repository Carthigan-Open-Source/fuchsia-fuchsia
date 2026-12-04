// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/usb-composite/usb-composite.h"

#include <lib/driver/compat/cpp/device_server.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/zx/time.h>

#include <string>
#include <vector>

#include <fbl/auto_lock.h>
#include <usb/descriptors.h>
#include <zxtest/zxtest.h>

#include "src/devices/usb/drivers/usb-composite/test-helper.h"
#include "src/devices/usb/drivers/usb-composite/usb-interface.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace usb_composite {

// Serves |usb_| and |fidl_usb_| to the driver as its parent's Banjo and FIDL USB protocols.
class Environment : public fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    async_dispatcher_t* dispatcher = fdf::Dispatcher::GetCurrent()->async_dispatcher();
    compat::DeviceServer::BanjoConfig config{ZX_PROTOCOL_USB};
    config.callbacks[ZX_PROTOCOL_USB] = [this]() {
      return compat::DeviceServer::GenericProtocol{
          .ops = usb_.GetProto()->ops,
          .ctx = usb_.GetProto()->ctx,
      };
    };
    device_server_.Initialize(component::kDefaultInstance, std::nullopt, std::move(config));
    zx_status_t status = device_server_.Serve(dispatcher, &to_driver_vfs);
    if (status != ZX_OK) {
      return zx::error(status);
    }
    return to_driver_vfs.AddService<fuchsia_hardware_usb::UsbService>(
        fuchsia_hardware_usb::UsbService::InstanceHandler({
            .device = fidl_usb_.CreateHandler(dispatcher),
        }));
  }

  MockUsb& usb() { return usb_; }
  FakeUsbFidlServer& fidl_usb() { return fidl_usb_; }

 private:
  MockUsb usb_;
  FakeUsbFidlServer fidl_usb_;
  compat::DeviceServer device_server_;
};

class TestConfig final {
 public:
  using DriverType = UsbComposite;
  using EnvironmentType = Environment;
};

// The name of the node that UsbComposite parents its interfaces to. It is the device id returned by
// the parent, formatted as "%03d".
constexpr char kCompositeNodeName[] = "010";

// UsbCompositeTest is templated on the configuration descriptor data used for the test,
// UsbCompositeTest<&kDescriptors> will set up a test fixture with a USB protocol client that
// implements GetDescriptors and GetDescriptorsLength for the provided kDescriptors.
template <auto* descriptors>
class UsbCompositeTest : public zxtest::Test {
 public:
  void SetUp() override {
    driver_test_.RunInEnvironmentTypeContext([this](Environment& env) {
      MockUsb& usb = env.usb();
      usb.ExpectGetDeviceDescriptor(usb_device_descriptor_t{
          .b_length = sizeof(usb_device_descriptor_t),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kDevice),
          .bcd_usb = 0,
          .b_device_class = 12,
          .b_device_sub_class = 14,
          .b_device_protocol = 16,
          .b_max_packet_size0 = 5,
          .id_vendor = 9,
          .id_product = 8,
          .bcd_device = 7,
          .i_manufacturer = 6,
          .i_product = 5,
          .i_serial_number = 0x12,
          .b_num_configurations = 1,
      });
      usb.ExpectGetConfiguration(5);
      usb.ExpectGetConfigurationDescriptorLength(ZX_OK, 5, sizeof(*descriptors));
      usb.ExpectGetConfigurationDescriptor(
          ZX_OK, 5,
          std::vector<uint8_t>(
              reinterpret_cast<const uint8_t*>(descriptors),
              reinterpret_cast<const uint8_t*>(descriptors) + sizeof(*descriptors)));
      usb.ExpectGetDeviceId(10);
      ExpectConfigureEndpoints(usb);
    });
    ASSERT_OK(driver_test_.StartDriver());
  }

  void TearDown() override { EXPECT_OK(driver_test_.StopDriver()); }

  struct init_test_expected_values_t {
    std::string name;
    size_t length;
    const uint8_t* start;
  };
  void InitTest(std::vector<init_test_expected_values_t> expected) {
    driver_test_.RunInNodeContext([&](fdf_testing::TestNode& node) {
      ASSERT_EQ(node.children().size(), 1u);
      ASSERT_TRUE(node.children().contains(kCompositeNodeName));
      fdf_testing::TestNode::ChildrenMap& interfaces =
          node.children().at(kCompositeNodeName).children();
      EXPECT_EQ(interfaces.size(), expected.size());
      for (const auto& e : expected) {
        EXPECT_TRUE(interfaces.contains(e.name), "Missing child node %s", e.name.c_str());
      }
    });

    // Interfaces are stored in the order they were published.
    driver_test_.RunInDriverContext([&](UsbComposite& driver) {
      std::vector<UsbInterface*> interfaces;
      {
        fbl::AutoLock _(&driver.lock_);
        ASSERT_EQ(driver.interfaces_.size(), expected.size());
        interfaces.reserve(driver.interfaces_.size());
        for (const auto& intf : driver.interfaces_) {
          interfaces.push_back(intf.get());
        }
      }
      for (size_t i = 0; i < expected.size(); i++) {
        UsbInterface* intf = interfaces[i];
        ASSERT_EQ(intf->UsbGetDescriptorsLength(), expected[i].length);
        std::vector<uint8_t> desc(expected[i].length);
        size_t actual;
        intf->UsbGetDescriptors(desc.data(), desc.size(), &actual);
        EXPECT_EQ(actual, desc.size());
        EXPECT_BYTES_EQ(expected[i].start, desc.data(), desc.size());
      }
    });
  }

  void SetClaimed(uint8_t interface_id) {
    driver_test_.RunInDriverContext([interface_id](UsbComposite& driver) {
      fbl::AutoLock _(&driver.lock_);
      driver.interface_statuses_[interface_id] = UsbComposite::InterfaceStatus::CLAIMED;
    });
  }

  static UsbInterface* GetInterface(UsbComposite& driver, uint8_t interface_id) {
    fbl::AutoLock _(&driver.lock_);
    return driver.GetInterfaceById(interface_id);
  }

  // Waits until the child node |name| has been removed and the driver has destroyed the
  // corresponding interface.
  void WaitForInterfaceRemoved(const std::string& name) {
    while (true) {
      bool node_present = driver_test_.RunInNodeContext<bool>([&](fdf_testing::TestNode& node) {
        auto composite = node.children().find(kCompositeNodeName);
        if (composite == node.children().end()) {
          return false;
        }
        return composite->second.children().contains(name);
      });
      bool removal_pending = driver_test_.RunInDriverContext<bool>([](UsbComposite& driver) {
        fbl::AutoLock _(&driver.lock_);
        return !driver.removed_interfaces_.empty();
      });
      if (!node_present && !removal_pending) {
        return;
      }
      zx::nanosleep(zx::deadline_after(zx::msec(1)));
    }
  }

  // Runs |task| with the parent's mock USB protocol.
  void WithUsb(fit::callback<void(MockUsb&)> task) {
    driver_test_.RunInEnvironmentTypeContext(
        [task = std::move(task)](Environment& env) mutable { task(env.usb()); });
  }

 protected:
  fdf_testing::BackgroundDriverTest<TestConfig> driver_test_;

 private:
  void ExpectConfigureEndpoints(MockUsb& usb);
};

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
    .config =
        {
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
    .interface1 =
        {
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
    .ep1_1 =
        {
            .b_length = sizeof(usb_endpoint_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
            .b_endpoint_address = 0x81,
            .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
            .w_max_packet_size = 1024,
            .b_interval = 0,
        },
    .ss_companion1 =
        {
            .b_length = sizeof(usb_ss_ep_comp_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kSsEpCompanion),
            .b_max_burst = 3,
            .bm_attributes = 0,
            .w_bytes_per_interval = 0,
        },
    .ep1_2 =
        {
            .b_length = sizeof(usb_endpoint_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
            .b_endpoint_address = 2,
            .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
            .w_max_packet_size = 1024,
            .b_interval = 0,
        },
    .ss_companion2 =
        {
            .b_length = sizeof(usb_ss_ep_comp_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kSsEpCompanion),
            .b_max_burst = 3,
            .bm_attributes = 0,
            .w_bytes_per_interval = 0,
        },
    .alt1_interface1 =
        {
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
    .ep1_alt1_1 =
        {
            .b_length = sizeof(usb_endpoint_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
            .b_endpoint_address = 0x85,
            .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
            .w_max_packet_size = 1024,
            .b_interval = 0,
        },
    .ep1_alt1_2 =
        {
            .b_length = sizeof(usb_endpoint_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
            .b_endpoint_address = 3,
            .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
            .w_max_packet_size = 1024,
            .b_interval = 0,
        },
    .alt1_interface2 =
        {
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
    .interface2 =
        {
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
    .ep2_1 =
        {
            .b_length = sizeof(usb_endpoint_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
            .b_endpoint_address = 0x82,
            .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
            .w_max_packet_size = 1024,
            .b_interval = 0,
        },
    .alt2_interface1 =
        {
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
    .ep2_alt1_1 =
        {
            .b_length = sizeof(usb_endpoint_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
            .b_endpoint_address = 0x1,
            .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
            .w_max_packet_size = 1024,
            .b_interval = 0,
        },
    .interface3 =
        {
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
  driver_test_.RunInDriverContext([](UsbComposite& driver) {
    // GetInterfaceById failed
    EXPECT_EQ(driver.ClaimInterface(3), ZX_ERR_INVALID_ARGS);

    // Success
    EXPECT_OK(driver.ClaimInterface(2));
  });
  // Claiming an interface that has a child node removes that node, after which the interface is
  // destroyed.
  WaitForInterfaceRemoved("ifc-002");

  // Already claimed.
  SetClaimed(1);
  driver_test_.RunInDriverContext(
      [](UsbComposite& driver) { EXPECT_EQ(driver.ClaimInterface(1), ZX_ERR_ALREADY_BOUND); });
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
        .callback =
            [](void* raw_ctx, usb_request_t* request) {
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
  });

  // Legitimately claiming interface 1 transfers ownership from ifc-001 to ifc-000 and immediately
  // revokes ifc-001's access.
  constexpr uint32_t kInterface2Len = static_cast<uint32_t>(
      offsetof(interface_config_t, interface3) - offsetof(interface_config_t, interface2));
  driver_test_.RunInDriverContext([&](UsbComposite& driver) {
    UsbInterface* intf0 = GetInterface(driver, 0);
    UsbInterface* intf1 = GetInterface(driver, 1);
    ASSERT_NOT_NULL(intf0);
    ASSERT_NOT_NULL(intf1);

    EXPECT_OK(intf0->UsbCompositeClaimInterface(&kTestInterface.interface2, kInterface2Len));
    EXPECT_TRUE(intf0->ContainsInterface(1));
    EXPECT_TRUE(intf0->ContainsEndpoint(0x82));
    EXPECT_TRUE(intf0->ContainsEndpoint(0x01));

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
    EXPECT_EQ(driver.SetInterface(1, 1, intf1), ZX_ERR_IO_NOT_PRESENT);
  });
  WaitForInterfaceRemoved("ifc-001");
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
    .config =
        {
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
    .association =
        {
            .b_length = sizeof(usb_interface_assoc_descriptor_t),
            .b_descriptor_type =
                fidl::ToUnderlying(fdescriptor::DescriptorType::kInterfaceAssociation),
            .b_first_interface = 0,
            .b_interface_count = 2,
            .b_function_class = 5,
            .b_function_sub_class = 3,
            .b_function_protocol = 2,
            .i_function = 1,
        },
    .interface1 =
        {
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
    .ep1_1 =
        {
            .b_length = sizeof(usb_endpoint_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
            .b_endpoint_address = 0x81,
            .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
            .w_max_packet_size = 1024,
            .b_interval = 0,
        },
    .ss_companion1 =
        {
            .b_length = sizeof(usb_ss_ep_comp_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kSsEpCompanion),
            .b_max_burst = 3,
            .bm_attributes = 0,
            .w_bytes_per_interval = 0,
        },
    .ep1_2 =
        {
            .b_length = sizeof(usb_endpoint_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
            .b_endpoint_address = 2,
            .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
            .w_max_packet_size = 1024,
            .b_interval = 0,
        },
    .ss_companion2 =
        {
            .b_length = sizeof(usb_ss_ep_comp_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kSsEpCompanion),
            .b_max_burst = 3,
            .bm_attributes = 0,
            .w_bytes_per_interval = 0,
        },
    .alt1_interface1 =
        {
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
    .ep1_alt1_1 =
        {
            .b_length = sizeof(usb_endpoint_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
            .b_endpoint_address = 0x85,
            .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
            .w_max_packet_size = 1024,
            .b_interval = 0,
        },
    .ep1_alt1_2 =
        {
            .b_length = sizeof(usb_endpoint_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
            .b_endpoint_address = 3,
            .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
            .w_max_packet_size = 1024,
            .b_interval = 0,
        },
    .alt1_interface2 =
        {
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
    .interface2 =
        {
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
    .ep2_1 =
        {
            .b_length = sizeof(usb_endpoint_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
            .b_endpoint_address = 0x82,
            .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
            .w_max_packet_size = 1024,
            .b_interval = 0,
        },
    .alt2_interface1 =
        {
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
    .ep2_alt1_1 =
        {
            .b_length = sizeof(usb_endpoint_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
            .b_endpoint_address = 0x1,
            .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
            .w_max_packet_size = 1024,
            .b_interval = 0,
        },
    .interface3 =
        {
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
    .config =
        {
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
    .association1 =
        {
            .b_length = sizeof(usb_interface_assoc_descriptor_t),
            .b_descriptor_type =
                fidl::ToUnderlying(fdescriptor::DescriptorType::kInterfaceAssociation),
            .b_first_interface = 0,
            .b_interface_count = 2,
            .b_function_class = 5,
            .b_function_sub_class = 3,
            .b_function_protocol = 2,
            .i_function = 1,
        },
    .interface1 =
        {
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
    .ep1_1 =
        {
            .b_length = sizeof(usb_endpoint_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
            .b_endpoint_address = 0x81,
            .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
            .w_max_packet_size = 1024,
            .b_interval = 0,
        },
    .ss_companion1 =
        {
            .b_length = sizeof(usb_ss_ep_comp_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kSsEpCompanion),
            .b_max_burst = 3,
            .bm_attributes = 0,
            .w_bytes_per_interval = 0,
        },
    .ep1_2 =
        {
            .b_length = sizeof(usb_endpoint_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
            .b_endpoint_address = 2,
            .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
            .w_max_packet_size = 1024,
            .b_interval = 0,
        },
    .ss_companion2 =
        {
            .b_length = sizeof(usb_ss_ep_comp_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kSsEpCompanion),
            .b_max_burst = 3,
            .bm_attributes = 0,
            .w_bytes_per_interval = 0,
        },
    .alt1_interface1 =
        {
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
    .ep1_alt1_1 =
        {
            .b_length = sizeof(usb_endpoint_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
            .b_endpoint_address = 0x85,
            .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
            .w_max_packet_size = 1024,
            .b_interval = 0,
        },
    .ep1_alt1_2 =
        {
            .b_length = sizeof(usb_endpoint_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
            .b_endpoint_address = 3,
            .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
            .w_max_packet_size = 1024,
            .b_interval = 0,
        },
    .alt1_interface2 =
        {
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
    .interface2 =
        {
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
    .ep2_1 =
        {
            .b_length = sizeof(usb_endpoint_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
            .b_endpoint_address = 0x82,
            .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
            .w_max_packet_size = 1024,
            .b_interval = 0,
        },
    .alt2_interface1 =
        {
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
    .ep2_alt1_1 =
        {
            .b_length = sizeof(usb_endpoint_descriptor_t),
            .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
            .b_endpoint_address = 0x1,
            .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
            .w_max_packet_size = 1024,
            .b_interval = 0,
        },
    .association2 =
        {
            .b_length = sizeof(usb_interface_assoc_descriptor_t),
            .b_descriptor_type =
                fidl::ToUnderlying(fdescriptor::DescriptorType::kInterfaceAssociation),
            .b_first_interface = 2,
            .b_interface_count = 1,
            .b_function_class = 5,
            .b_function_sub_class = 3,
            .b_function_protocol = 2,
            .i_function = 1,
        },
    .interface3 =
        {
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
    .config =
        {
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
    .truncated_association =
        {
            2,
            fidl::ToUnderlying(fdescriptor::DescriptorType::kInterfaceAssociation),
        },
    .interface1 =
        {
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
    .config =
        {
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
    .association =
        {
            .b_length = sizeof(usb_interface_assoc_descriptor_t) + 2,
            .b_descriptor_type =
                fidl::ToUnderlying(fdescriptor::DescriptorType::kInterfaceAssociation),
            .b_first_interface = 0,
            .b_interface_count = 1,
            .b_function_class = 5,
            .b_function_sub_class = 3,
            .b_function_protocol = 2,
            .i_function = 1,
        },
    .association_extra = {0xaa, 0xbb},
    .interface1 =
        {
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
    .interface2 =
        {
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

}  // namespace usb_composite
