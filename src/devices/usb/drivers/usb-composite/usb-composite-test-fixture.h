// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_USB_DRIVERS_USB_COMPOSITE_USB_COMPOSITE_TEST_FIXTURE_H_
#define SRC_DEVICES_USB_DRIVERS_USB_COMPOSITE_USB_COMPOSITE_TEST_FIXTURE_H_

#include <lib/driver/compat/cpp/device_server.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/zx/time.h>

#include <string>
#include <vector>

#include <bind/fuchsia/cpp/bind.h>
#include <fbl/auto_lock.h>
#include <usb/descriptors.h>
#include <zxtest/zxtest.h>

#include "src/devices/usb/drivers/usb-composite/test-helper.h"
#include "src/devices/usb/drivers/usb-composite/usb-composite.h"
#include "src/devices/usb/drivers/usb-composite/usb-interface.h"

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
inline constexpr char kCompositeNodeName[] = "010";

// Configures |usb| with standard device/configuration descriptor expectations for |descriptors|.
inline void ExpectCompositeDescriptorSetup(MockUsb& usb, const void* descriptors, size_t length,
                                           uint8_t config_value = 5) {
  usb.ExpectGetDeviceDescriptor(usb_device_descriptor_t{
      .b_length = sizeof(usb_device_descriptor_t),
      .b_descriptor_type =
          fidl::ToUnderlying(fuchsia_hardware_usb_descriptor::DescriptorType::kDevice),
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
  usb.ExpectGetConfiguration(config_value);
  usb.ExpectGetConfigurationDescriptorLength(ZX_OK, config_value, length);
  usb.ExpectGetConfigurationDescriptor(
      ZX_OK, config_value,
      std::vector<uint8_t>(reinterpret_cast<const uint8_t*>(descriptors),
                           reinterpret_cast<const uint8_t*>(descriptors) + length));
  usb.ExpectGetDeviceId(10);
}

// UsbCompositeTest is templated on the configuration descriptor data used for the test,
// UsbCompositeTest<&kDescriptors> will set up a test fixture with a USB protocol client that
// implements GetDescriptors and GetDescriptorsLength for the provided kDescriptors.
template <auto* descriptors>
class UsbCompositeTest : public zxtest::Test {
 public:
  void SetUp() override {
    driver_test_.RunInEnvironmentTypeContext([this](Environment& env) {
      MockUsb& usb = env.usb();
      ExpectCompositeDescriptorSetup(usb, descriptors, sizeof(*descriptors));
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
        ASSERT_TRUE(interfaces.contains(e.name), "Missing child node %s", e.name.c_str());
        size_t service_prop_count = 0;
        for (const auto& prop : interfaces.at(e.name).GetProperties()) {
          if (prop.key() == bind_fuchsia::SERVICE) {
            ++service_prop_count;
            ASSERT_TRUE(prop.value().string_value().has_value());
            EXPECT_EQ(prop.value().string_value().value(), fuchsia_hardware_usb::UsbService::Name);
          }
        }
        EXPECT_EQ(service_prop_count, 1u);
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

  void SetAvailable(uint8_t interface_id) {
    driver_test_.RunInDriverContext([interface_id](UsbComposite& driver) {
      fbl::AutoLock _(&driver.lock_);
      driver.interface_statuses_[interface_id] = UsbComposite::InterfaceStatus::AVAILABLE;
    });
  }

  static UsbInterface* GetInterface(UsbComposite& driver, uint8_t interface_id) {
    fbl::AutoLock _(&driver.lock_);
    auto it = driver.FindInterfaceById(interface_id);
    return it != driver.interfaces_.end() ? it->get() : nullptr;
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

  static zx_status_t AddInterfaceAssoc(UsbComposite& driver,
                                       const usb_interface_assoc_descriptor_t* assoc_desc,
                                       size_t length) {
    return driver.AddInterfaceAssoc(assoc_desc, length);
  }

  static bool IsInterfaceAvailable(UsbComposite& driver, uint8_t interface_id) {
    fbl::AutoLock _(&driver.lock_);
    return driver.interface_statuses_[interface_id] == UsbComposite::InterfaceStatus::AVAILABLE;
  }

  static const std::shared_ptr<fdf::OutgoingDirectory>& Outgoing(UsbComposite& driver) {
    return driver.outgoing();
  }

 protected:
  fdf_testing::BackgroundDriverTest<TestConfig> driver_test_;

 private:
  void ExpectConfigureEndpoints(MockUsb& usb);
};

}  // namespace usb_composite

#endif  // SRC_DEVICES_USB_DRIVERS_USB_COMPOSITE_USB_COMPOSITE_TEST_FIXTURE_H_
