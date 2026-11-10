// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/usb-bus/usb-bus.h"

#include <fidl/fuchsia.hardware.usb.device/cpp/wire.h>
#include <fidl/fuchsia.hardware.usb.hci/cpp/wire.h>
#include <lib/driver/compat/cpp/device_server.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/sync/cpp/completion.h>

#include <algorithm>
#include <optional>
#include <string>
#include <vector>

#include <bind/fuchsia/cpp/bind.h>
#include <bind/fuchsia/usb/cpp/bind.h>
#include <zxtest/zxtest.h>

#include "src/devices/usb/drivers/usb-bus/tests/common.h"
#include "src/devices/usb/drivers/usb-bus/usb-device.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace usb_bus {

// Serves a FakeHci to the driver as its parent's Banjo and FIDL HCI protocols.
class Environment : public fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    async_dispatcher_t* dispatcher = fdf::Dispatcher::GetCurrent()->async_dispatcher();
    hci_ = std::make_unique<FakeHci>(dispatcher);

    compat::DeviceServer::BanjoConfig config{ZX_PROTOCOL_USB_HCI};
    config.callbacks[ZX_PROTOCOL_USB_HCI] = [this]() {
      return compat::DeviceServer::GenericProtocol{
          .ops = hci_->proto()->ops,
          .ctx = hci_->proto()->ctx,
      };
    };
    device_server_.Initialize(component::kDefaultInstance, std::nullopt, std::move(config));
    if (zx_status_t status = device_server_.Serve(dispatcher, &to_driver_vfs); status != ZX_OK) {
      return zx::error(status);
    }

    return to_driver_vfs.AddService<fuchsia_hardware_usb_hci::UsbHciService>(
        fuchsia_hardware_usb_hci::UsbHciService::InstanceHandler({
            .device =
                [this, dispatcher](fidl::ServerEnd<fuchsia_hardware_usb_hci::UsbHci> server_end) {
                  fidl::BindServer(dispatcher, std::move(server_end), hci_.get());
                },
        }));
  }

  FakeHci& hci() { return *hci_; }

 private:
  std::unique_ptr<FakeHci> hci_;
  compat::DeviceServer device_server_;
};

class TestConfig final {
 public:
  using DriverType = UsbBus;
  using EnvironmentType = Environment;
};

class BusTest : public zxtest::Test {
 public:
  void SetUp() override { ASSERT_OK(driver_test_.StartDriver()); }

  void TearDown() override { EXPECT_OK(driver_test_.StopDriver()); }

 protected:
  // Returns the names of the device nodes published under the "usb-bus" node.
  std::vector<std::string> DeviceNodeNames() {
    return driver_test_.RunInNodeContext<std::vector<std::string>>([](fdf_testing::TestNode& node) {
      std::vector<std::string> names;
      auto bus = node.children().find(std::string(UsbBus::kBusNodeName));
      if (bus == node.children().end()) {
        return names;
      }
      for (const auto& [name, child] : bus->second.children()) {
        names.push_back(name);
      }
      return names;
    });
  }

  bool HasDevice(uint32_t device_id) {
    return driver_test_.RunInDriverContext<bool>(
        [device_id](UsbBus& bus) { return bus.devices_[device_id] != nullptr; });
  }

  fbl::RefPtr<UsbDevice> GetDevice(uint32_t device_id) {
    return driver_test_.RunInDriverContext<fbl::RefPtr<UsbDevice>>(
        [device_id](UsbBus& bus) { return bus.devices_[device_id]; });
  }

  // Devices must be released on the driver dispatcher.
  void ReleaseDevice(fbl::RefPtr<UsbDevice> device) {
    driver_test_.RunInDriverContext(
        [device = std::move(device)](UsbBus& bus) mutable { device.reset(); });
  }

  // Returns a copy of the bus interface that the driver registered with the HCI.
  ddk::UsbBusInterfaceProtocolClient GetBusInterface() {
    return driver_test_.RunInEnvironmentTypeContext<ddk::UsbBusInterfaceProtocolClient>(
        [](Environment& env) { return env.hci().bus_intf(); });
  }

  // Calls a UsbHciInterface method on the HCI's client, from the environment's dispatcher, and
  // waits for the reply.
  template <typename Method, typename Call>
  fidl::WireResultUnwrapType<Method> CallHciInterface(Call call) {
    libsync::Completion completion;
    std::optional<fidl::WireResultUnwrapType<Method>> result;
    driver_test_.RunInEnvironmentTypeContext([&](Environment& env) {
      call(env.hci().hci_interface_client())
          .ThenExactlyOnce([&](fidl::WireUnownedResult<Method>& response) {
            if (response.ok()) {
              result.emplace(*response.Unwrap());
            } else {
              result.emplace(fit::error(response.status()));
            }
            completion.Signal();
          });
    });
    completion.Wait();
    return *result;
  }

  void AddDeviceFidl(uint32_t device_id, uint32_t hub_id, fdescriptor::UsbSpeed speed) {
    auto result = CallHciInterface<fuchsia_hardware_usb_hci::UsbHciInterface::AddDevice>(
        [&](auto& client) { return client->AddDevice(device_id, hub_id, speed); });
    ASSERT_TRUE(result.is_ok());
  }

  fdf_testing::BackgroundDriverTest<TestConfig> driver_test_;
};

TEST_F(BusTest, StartPublishesBusNode) {
  driver_test_.RunInNodeContext([](fdf_testing::TestNode& node) {
    ASSERT_EQ(node.children().size(), 1u);
    EXPECT_TRUE(node.children().contains(std::string(UsbBus::kBusNodeName)));
  });
  EXPECT_TRUE(DeviceNodeNames().empty());
}

TEST_F(BusTest, FidlAddDevice) {
  AddDeviceFidl(2, 0, fdescriptor::UsbSpeed::kFull);

  EXPECT_EQ(DeviceNodeNames(), std::vector<std::string>{"002"});

  // The device node carries the device descriptor's bind properties.
  driver_test_.RunInNodeContext([](fdf_testing::TestNode& node) {
    auto properties =
        node.children().at(std::string(UsbBus::kBusNodeName)).children().at("002").GetProperties();
    auto contains = [&](const fuchsia_driver_framework::NodeProperty2& expected) {
      return std::find(properties.begin(), properties.end(), expected) != properties.end();
    };
    EXPECT_TRUE(contains(
        fdf::MakeProperty2(bind_fuchsia::PROTOCOL, bind_fuchsia_usb::BIND_PROTOCOL_DEVICE)));
    EXPECT_TRUE(contains(fdf::MakeProperty2(bind_fuchsia::USB_VID, uint32_t{kVendorId})));
    EXPECT_TRUE(contains(fdf::MakeProperty2(bind_fuchsia::USB_PID, uint32_t{kProductId})));
    EXPECT_TRUE(contains(fdf::MakeProperty2(bind_fuchsia::USB_CLASS, uint32_t{kDeviceClass})));
    EXPECT_TRUE(
        contains(fdf::MakeProperty2(bind_fuchsia::USB_SUBCLASS, uint32_t{kDeviceSubclass})));
    EXPECT_TRUE(
        contains(fdf::MakeProperty2(bind_fuchsia::USB_PROTOCOL, uint32_t{kDeviceProtocol})));
  });
}

TEST_F(BusTest, FidlAddDeviceAlreadyPresent) {
  AddDeviceFidl(2, 0, fdescriptor::UsbSpeed::kFull);

  auto result = CallHciInterface<fuchsia_hardware_usb_hci::UsbHciInterface::AddDevice>(
      [](auto& client) { return client->AddDevice(2, 0, fdescriptor::UsbSpeed::kFull); });
  ASSERT_TRUE(result.is_error());
  EXPECT_EQ(result.error_value(), ZX_ERR_BAD_STATE);
  EXPECT_EQ(DeviceNodeNames(), std::vector<std::string>{"002"});
}

TEST_F(BusTest, DevfsDeviceConnection) {
  AddDeviceFidl(2, 7, fdescriptor::UsbSpeed::kFull);

  zx::result channel =
      driver_test_.RunInNodeContext<zx::result<zx::channel>>([](fdf_testing::TestNode& node) {
        return node.children()
            .at(std::string(UsbBus::kBusNodeName))
            .children()
            .at("002")
            .ConnectToDevice();
      });
  ASSERT_OK(channel);
  fidl::WireSyncClient client(
      fidl::ClientEnd<fuchsia_hardware_usb_device::Device>(std::move(*channel)));

  auto device_id = client->GetDeviceId();
  ASSERT_OK(device_id.status());
  EXPECT_EQ(device_id->device_id, 2u);

  auto hub_id = client->GetHubDeviceId();
  ASSERT_OK(hub_id.status());
  EXPECT_EQ(hub_id->hub_device_id, 7u);
}

TEST_F(BusTest, FidlRemoveDeviceNotFound) {
  // ID 100 out of range and should return an error.
  auto result = CallHciInterface<fuchsia_hardware_usb_hci::UsbHciInterface::RemoveDevice>(
      [](auto& client) { return client->RemoveDevice(100); });
  ASSERT_TRUE(result.is_error());
  EXPECT_EQ(result.error_value(), ZX_ERR_INVALID_ARGS);
}

TEST_F(BusTest, FidlRemoveDeviceNotPresent) {
  // ID 5 is in range but no device has been added there.
  auto result = CallHciInterface<fuchsia_hardware_usb_hci::UsbHciInterface::RemoveDevice>(
      [](auto& client) { return client->RemoveDevice(5); });
  ASSERT_TRUE(result.is_error());
  EXPECT_EQ(result.error_value(), ZX_ERR_BAD_STATE);
}

TEST_F(BusTest, FidlRemoveDevice) {
  AddDeviceFidl(6, 0, fdescriptor::UsbSpeed::kFull);
  ASSERT_EQ(DeviceNodeNames(), std::vector<std::string>{"006"});

  // The reply is sent once the device's node has been removed.
  auto result = CallHciInterface<fuchsia_hardware_usb_hci::UsbHciInterface::RemoveDevice>(
      [](auto& client) { return client->RemoveDevice(6); });
  ASSERT_TRUE(result.is_ok());
  EXPECT_TRUE(DeviceNodeNames().empty());
  EXPECT_FALSE(HasDevice(6));
}

TEST_F(BusTest, FidlRemoveDeviceAlreadyInProgress) {
  AddDeviceFidl(6, 0, fdescriptor::UsbSpeed::kFull);

  libsync::Completion completion1;
  libsync::Completion completion2;
  driver_test_.RunInEnvironmentTypeContext([&](Environment& env) {
    auto& client = env.hci().hci_interface_client();
    client->RemoveDevice(6).ThenExactlyOnce(
        [&](fidl::WireUnownedResult<fuchsia_hardware_usb_hci::UsbHciInterface::RemoveDevice>&
                response) {
          EXPECT_TRUE(response.ok());
          EXPECT_TRUE(response->is_ok());
          completion1.Signal();
        });
    // This second call should fail with ZX_ERR_BAD_STATE, whether or not the first removal has
    // completed by the time it is handled.
    client->RemoveDevice(6).ThenExactlyOnce(
        [&](fidl::WireUnownedResult<fuchsia_hardware_usb_hci::UsbHciInterface::RemoveDevice>&
                response) {
          EXPECT_TRUE(response.ok());
          EXPECT_EQ(response->error_value(), ZX_ERR_BAD_STATE);
          completion2.Signal();
        });
  });

  completion2.Wait();
  completion1.Wait();
  EXPECT_TRUE(DeviceNodeNames().empty());
}

TEST_F(BusTest, FidlResetPort) {
  AddDeviceFidl(3, 0, fdescriptor::UsbSpeed::kFull);

  auto result = CallHciInterface<fuchsia_hardware_usb_hci::UsbHciInterface::ResetPort>(
      [](auto& client) { return client->ResetPort(3, 1, true); });
  ASSERT_TRUE(result.is_error());
  // It should return ZX_ERR_BAD_STATE because it's not a hub.
  EXPECT_EQ(result.error_value(), ZX_ERR_BAD_STATE);
}

TEST_F(BusTest, FidlReinitializeDevice) {
  AddDeviceFidl(4, 0, fdescriptor::UsbSpeed::kFull);
  // Hold a reference to the old device so that the new device can't be allocated at its address.
  fbl::RefPtr<UsbDevice> old_device = GetDevice(4);
  ASSERT_NOT_NULL(old_device);

  // The reply is sent once the old device's node has been removed and the new one added.
  auto result = CallHciInterface<fuchsia_hardware_usb_hci::UsbHciInterface::ReinitializeDevice>(
      [](auto& client) { return client->ReinitializeDevice(4); });
  ASSERT_TRUE(result.is_ok());

  // After re-initialization, exactly one new device should have been added.
  EXPECT_EQ(DeviceNodeNames(), std::vector<std::string>{"004"});
  fbl::RefPtr<UsbDevice> new_device = GetDevice(4);
  ASSERT_NOT_NULL(new_device);
  EXPECT_NE(old_device.get(), new_device.get());
  ReleaseDevice(std::move(old_device));
  ReleaseDevice(std::move(new_device));
}

TEST_F(BusTest, BanjoAddAndRemoveDevice) {
  // The banjo bus interface may be called from any thread. Call it from the test thread, which is
  // neither the driver's nor the environment's dispatcher.
  ddk::UsbBusInterfaceProtocolClient bus_intf = GetBusInterface();
  ASSERT_TRUE(bus_intf.is_valid());

  ASSERT_OK(bus_intf.AddDevice(1, 0, USB_SPEED_FULL));
  ASSERT_EQ(DeviceNodeNames(), std::vector<std::string>{"001"});

  // This removes the device's node, after which the bus drops the device.
  ASSERT_OK(bus_intf.RemoveDevice(1));
  while (HasDevice(1)) {
    zx::nanosleep(zx::deadline_after(zx::msec(1)));
  }
  EXPECT_TRUE(DeviceNodeNames().empty());
}

TEST(BusStopTest, StopClearsBusInterface) {
  fdf_testing::BackgroundDriverTest<TestConfig> driver_test;
  ASSERT_OK(driver_test.StartDriver());
  driver_test.RunInEnvironmentTypeContext(
      [](Environment& env) { EXPECT_TRUE(env.hci().bus_intf().is_valid()); });

  ASSERT_OK(driver_test.StopDriver());
  driver_test.RunInEnvironmentTypeContext(
      [](Environment& env) { EXPECT_FALSE(env.hci().bus_intf().is_valid()); });
}

TEST(BusStopTest, OperationsAfterStopRejected) {
  fdf_testing::BackgroundDriverTest<TestConfig> driver_test;
  ASSERT_OK(driver_test.StartDriver());
  driver_test.RunInDriverContext(
      [](UsbBus& bus) { ASSERT_OK(bus.UsbBusInterfaceAddDevice(1, 0, USB_SPEED_FULL)); });

  ASSERT_OK(driver_test.StopDriver());

  // Any device addition, removal or reinitialization that races with teardown must be rejected.
  driver_test.RunInDriverContext([](UsbBus& bus) {
    EXPECT_EQ(bus.UsbBusInterfaceAddDevice(2, 0, USB_SPEED_FULL), ZX_ERR_BAD_STATE);
    EXPECT_EQ(bus.UsbBusInterfaceRemoveDevice(1), ZX_ERR_BAD_STATE);
    EXPECT_EQ(bus.UsbBusInterfaceReinitializeDevice(1), ZX_ERR_BAD_STATE);
  });
}

}  // namespace usb_bus
