// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/usb-bus/usb-bus.h"

#include <fidl/fuchsia.hardware.usb.device/cpp/wire.h>
#include <fidl/fuchsia.hardware.usb.hci/cpp/wire.h>
#include <lib/driver/compat/cpp/device_server.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/fit/defer.h>
#include <lib/fpromise/single_threaded_executor.h>
#include <lib/inspect/cpp/hierarchy.h>
#include <lib/inspect/cpp/reader.h>
#include <lib/sync/cpp/completion.h>

#include <algorithm>
#include <atomic>
#include <cstdint>
#include <memory>
#include <optional>
#include <string>
#include <vector>

#include <bind/fuchsia/cpp/bind.h>
#include <bind/fuchsia/usb/cpp/bind.h>
#include <usb/request-cpp.h>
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
    hci_->set_set_interface_status(initial_set_interface_status_);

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
            .device = [this,
                       dispatcher](fidl::ServerEnd<fuchsia_hardware_usb_hci::UsbHci> server_end) {
              fidl::BindServer(dispatcher, std::move(server_end), hci_.get());
            },
        }));
  }

  FakeHci& hci() { return *hci_; }
  void set_initial_set_interface_status(zx_status_t status) {
    initial_set_interface_status_ = status;
  }

 private:
  zx_status_t initial_set_interface_status_ = ZX_OK;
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

  inspect::Hierarchy ReadInspect() {
    return driver_test_.RunInDriverContext<inspect::Hierarchy>([](UsbBus& bus) {
      auto result = fpromise::run_single_threaded(inspect::ReadFromInspector(bus.inspector()));
      ZX_ASSERT(result.is_ok());
      return result.take_value();
    });
  }

  uint64_t ReadBusUintProperty(const std::string& name) {
    auto hierarchy = ReadInspect();
    const auto* bus_node = hierarchy.GetByPath({"usb_bus"});
    EXPECT_NOT_NULL(bus_node);
    if (!bus_node) {
      return UINT64_MAX;
    }
    const auto* prop = bus_node->node().get_property<inspect::UintPropertyValue>(name);
    EXPECT_NOT_NULL(prop);
    return prop ? prop->value() : UINT64_MAX;
  }

  uint64_t ReadDeviceUintProperty(uint32_t device_id, const std::string& name) {
    auto hierarchy = ReadInspect();
    const auto* dev_node = hierarchy.GetByPath({"usb_bus", "devices", std::to_string(device_id)});
    EXPECT_NOT_NULL(dev_node);
    if (!dev_node) {
      return UINT64_MAX;
    }
    const auto* prop = dev_node->node().get_property<inspect::UintPropertyValue>(name);
    EXPECT_NOT_NULL(prop);
    return prop ? prop->value() : UINT64_MAX;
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
    EXPECT_TRUE(contains(fdf::MakeProperty2(bind_fuchsia_usb::VID, uint32_t{kVendorId})));
    EXPECT_TRUE(contains(fdf::MakeProperty2(bind_fuchsia_usb::PID, uint32_t{kProductId})));
    EXPECT_TRUE(contains(fdf::MakeProperty2(bind_fuchsia_usb::CLASS, uint32_t{kDeviceClass})));
    EXPECT_TRUE(
        contains(fdf::MakeProperty2(bind_fuchsia_usb::SUBCLASS, uint32_t{kDeviceSubclass})));
    EXPECT_TRUE(
        contains(fdf::MakeProperty2(bind_fuchsia_usb::PROTOCOL, uint32_t{kDeviceProtocol})));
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

TEST(BusStartTest, StartFailsWhenSetInterfaceFails) {
  fdf_testing::BackgroundDriverTest<TestConfig> driver_test;
  driver_test.RunInEnvironmentTypeContext(
      [](Environment& env) { env.set_initial_set_interface_status(ZX_ERR_NOT_SUPPORTED); });
  zx::result<> start_result = driver_test.StartDriver();
  ASSERT_TRUE(start_result.is_error());
  EXPECT_EQ(start_result.error_value(), ZX_ERR_NOT_SUPPORTED);
}

TEST(BusStopTest, StopClosesHciInterface) {
  fdf_testing::BackgroundDriverTest<TestConfig> driver_test;
  ASSERT_OK(driver_test.StartDriver());
  std::shared_ptr<libsync::Completion> closed;
  std::shared_ptr<std::atomic<zx_status_t>> close_status;
  driver_test.RunInEnvironmentTypeContext([&](Environment& env) {
    EXPECT_TRUE(env.hci().hci_interface_client().is_valid());
    closed = env.hci().hci_interface_closed();
    close_status = env.hci().hci_interface_close_status();
  });
  ASSERT_NOT_NULL(closed);
  EXPECT_FALSE(closed->signaled());

  ASSERT_OK(driver_test.StopDriver());
  closed->Wait();
  EXPECT_EQ(close_status->load(std::memory_order_acquire), ZX_ERR_PEER_CLOSED);
}

TEST(BusStopTest, OperationsAfterStopRejected) {
  fdf_testing::BackgroundDriverTest<TestConfig> driver_test;
  ASSERT_OK(driver_test.StartDriver());
  std::shared_ptr<libsync::Completion> closed;
  driver_test.RunInEnvironmentTypeContext(
      [&](Environment& env) { closed = env.hci().hci_interface_closed(); });

  auto call_after_stop = [&](auto call) {
    libsync::Completion done;
    bool ok = true;
    driver_test.RunInEnvironmentTypeContext([&](Environment& env) {
      call(env.hci().hci_interface_client(), [&](bool call_ok) {
        ok = call_ok;
        done.Signal();
      });
    });
    done.Wait();
    return ok;
  };

  ASSERT_OK(driver_test.StopDriver());
  closed->Wait();

  // Any device addition, removal, port reset or reinitialization after Stop() must fail.
  EXPECT_FALSE(call_after_stop([](auto& client, auto done) {
    client->AddDevice(2, 0, fdescriptor::UsbSpeed::kFull)
        .ThenExactlyOnce([done = std::move(done)](auto& response) { done(response.ok()); });
  }));
  EXPECT_FALSE(call_after_stop([](auto& client, auto done) {
    client->RemoveDevice(1).ThenExactlyOnce(
        [done = std::move(done)](auto& response) { done(response.ok()); });
  }));
  EXPECT_FALSE(call_after_stop([](auto& client, auto done) {
    client->ResetPort(1, 0, true).ThenExactlyOnce([done = std::move(done)](auto& response) {
      done(response.ok());
    });
  }));
  EXPECT_FALSE(call_after_stop([](auto& client, auto done) {
    client->ReinitializeDevice(1).ThenExactlyOnce(
        [done = std::move(done)](auto& response) { done(response.ok()); });
  }));
}

TEST_F(BusTest, InspectDiagnostics) {
  // 1. Add device 1 via FIDL.
  AddDeviceFidl(1, 0, fdescriptor::UsbSpeed::kFull);

  auto hierarchy = ReadInspect();

  // Validate root/usb_bus properties.
  const auto* bus_node = hierarchy.GetByPath({"usb_bus"});
  ASSERT_NOT_NULL(bus_node);

  const auto* total_devices =
      bus_node->node().get_property<inspect::UintPropertyValue>("total_devices");
  ASSERT_NOT_NULL(total_devices);
  EXPECT_EQ(total_devices->value(), 1u);

  const auto* enum_failures =
      bus_node->node().get_property<inspect::UintPropertyValue>("enumeration_failures");
  ASSERT_NOT_NULL(enum_failures);
  EXPECT_EQ(enum_failures->value(), 0u);

  const auto* descriptor_errors =
      bus_node->node().get_property<inspect::UintPropertyValue>("descriptor_errors");
  ASSERT_NOT_NULL(descriptor_errors);
  EXPECT_EQ(descriptor_errors->value(), 0u);

  const auto* hub_port_resets =
      bus_node->node().get_property<inspect::UintPropertyValue>("hub_port_resets");
  ASSERT_NOT_NULL(hub_port_resets);
  EXPECT_EQ(hub_port_resets->value(), 0u);

  const auto* reinit_count =
      bus_node->node().get_property<inspect::UintPropertyValue>("reinitialization_count");
  ASSERT_NOT_NULL(reinit_count);
  EXPECT_EQ(reinit_count->value(), 0u);

  // Validate device 1 node under usb_bus/devices/1.
  const auto* dev_node = hierarchy.GetByPath({"usb_bus", "devices", "1"});
  ASSERT_NOT_NULL(dev_node);

  const auto* hub_id = dev_node->node().get_property<inspect::UintPropertyValue>("hub_id");
  ASSERT_NOT_NULL(hub_id);
  EXPECT_EQ(hub_id->value(), 0u);

  const auto* speed = dev_node->node().get_property<inspect::StringPropertyValue>("speed");
  ASSERT_NOT_NULL(speed);
  EXPECT_EQ(speed->value(), "full");

  const auto* vid = dev_node->node().get_property<inspect::UintPropertyValue>("vid");
  ASSERT_NOT_NULL(vid);
  EXPECT_EQ(vid->value(), kVendorId);

  const auto* pid = dev_node->node().get_property<inspect::UintPropertyValue>("pid");
  ASSERT_NOT_NULL(pid);
  EXPECT_EQ(pid->value(), kProductId);

  const auto* device_class =
      dev_node->node().get_property<inspect::UintPropertyValue>("device_class");
  ASSERT_NOT_NULL(device_class);
  EXPECT_EQ(device_class->value(), kDeviceClass);

  const auto* device_subclass =
      dev_node->node().get_property<inspect::UintPropertyValue>("device_subclass");
  ASSERT_NOT_NULL(device_subclass);
  EXPECT_EQ(device_subclass->value(), kDeviceSubclass);

  const auto* device_protocol =
      dev_node->node().get_property<inspect::UintPropertyValue>("device_protocol");
  ASSERT_NOT_NULL(device_protocol);
  EXPECT_EQ(device_protocol->value(), kDeviceProtocol);

  const auto* current_config =
      dev_node->node().get_property<inspect::UintPropertyValue>("current_configuration");
  ASSERT_NOT_NULL(current_config);
  EXPECT_EQ(current_config->value(), 1u);

  const auto* endpoint_resets =
      dev_node->node().get_property<inspect::UintPropertyValue>("endpoint_resets");
  ASSERT_NOT_NULL(endpoint_resets);
  EXPECT_EQ(endpoint_resets->value(), 0u);

  const auto* control_transfer_errors =
      dev_node->node().get_property<inspect::UintPropertyValue>("control_transfer_errors");
  ASSERT_NOT_NULL(control_transfer_errors);
  EXPECT_EQ(control_transfer_errors->value(), 0u);

  const auto* reinit_without_reset_errors =
      dev_node->node().get_property<inspect::UintPropertyValue>("reinit_without_reset_errors");
  ASSERT_NOT_NULL(reinit_without_reset_errors);
  EXPECT_EQ(reinit_without_reset_errors->value(), 0u);

  const auto* descriptor_retries =
      dev_node->node().get_property<inspect::UintPropertyValue>("descriptor_retries");
  ASSERT_NOT_NULL(descriptor_retries);
  EXPECT_EQ(descriptor_retries->value(), 0u);
  EXPECT_NULL(dev_node->node().get_property<inspect::UintPropertyValue>("descriptor_errors"));

  const auto* max_queue_depth =
      dev_node->node().get_property<inspect::UintPropertyValue>("max_callback_queue_depth");
  ASSERT_NOT_NULL(max_queue_depth);
  EXPECT_EQ(max_queue_depth->value(), 0u);

  const auto* queue_depth =
      dev_node->node().get_property<inspect::UintPropertyValue>("callback_queue_depth");
  ASSERT_NOT_NULL(queue_depth);
  EXPECT_EQ(queue_depth->value(), 0u);

  // 2. Remove device 1 and verify node cleanup and total_devices decrement.
  auto remove_result = CallHciInterface<fuchsia_hardware_usb_hci::UsbHciInterface::RemoveDevice>(
      [](auto& client) { return client->RemoveDevice(1); });
  ASSERT_TRUE(remove_result.is_ok());

  auto hierarchy_after = ReadInspect();
  const auto* bus_node_after = hierarchy_after.GetByPath({"usb_bus"});
  ASSERT_NOT_NULL(bus_node_after);
  const auto* total_devices_after =
      bus_node_after->node().get_property<inspect::UintPropertyValue>("total_devices");
  ASSERT_NOT_NULL(total_devices_after);
  EXPECT_EQ(total_devices_after->value(), 0u);

  EXPECT_NULL(hierarchy_after.GetByPath({"usb_bus", "devices", "1"}));
}

TEST_F(BusTest, InspectCountersValidation) {
  // Add device 1 so we have a valid target for ResetPort and ReinitializeDevice.
  AddDeviceFidl(1, 0, fdescriptor::UsbSpeed::kFull);

  // 1. Invalid ResetPort calls must not increment hub_port_resets; valid calls must.
  auto invalid_reset_oob = CallHciInterface<fuchsia_hardware_usb_hci::UsbHciInterface::ResetPort>(
      [](auto& client) { return client->ResetPort(100, 0, true); });
  ASSERT_TRUE(invalid_reset_oob.is_error());
  EXPECT_EQ(invalid_reset_oob.error_value(), ZX_ERR_INVALID_ARGS);

  auto invalid_reset_missing =
      CallHciInterface<fuchsia_hardware_usb_hci::UsbHciInterface::ResetPort>(
          [](auto& client) { return client->ResetPort(5, 0, true); });
  ASSERT_TRUE(invalid_reset_missing.is_error());
  EXPECT_EQ(invalid_reset_missing.error_value(), ZX_ERR_INVALID_ARGS);
  EXPECT_EQ(ReadBusUintProperty("hub_port_resets"), 0u);

  // Device 1 exists (passes validation) and fails inside HubResetPort since it is not a hub.
  auto reset_non_hub = CallHciInterface<fuchsia_hardware_usb_hci::UsbHciInterface::ResetPort>(
      [](auto& client) { return client->ResetPort(1, 0, true); });
  ASSERT_TRUE(reset_non_hub.is_error());
  EXPECT_EQ(reset_non_hub.error_value(), ZX_ERR_BAD_STATE);
  EXPECT_EQ(ReadBusUintProperty("hub_port_resets"), 1u);

  // 2. Invalid ReinitializeDevice calls must not increment reinitialization_count.
  auto invalid_reinit_oob =
      CallHciInterface<fuchsia_hardware_usb_hci::UsbHciInterface::ReinitializeDevice>(
          [](auto& client) { return client->ReinitializeDevice(100); });
  ASSERT_TRUE(invalid_reinit_oob.is_error());
  EXPECT_EQ(invalid_reinit_oob.error_value(), ZX_ERR_INVALID_ARGS);

  auto invalid_reinit_missing =
      CallHciInterface<fuchsia_hardware_usb_hci::UsbHciInterface::ReinitializeDevice>(
          [](auto& client) { return client->ReinitializeDevice(5); });
  ASSERT_TRUE(invalid_reinit_missing.is_error());
  EXPECT_EQ(invalid_reinit_missing.error_value(), ZX_ERR_BAD_STATE);
  EXPECT_EQ(ReadBusUintProperty("reinitialization_count"), 0u);

  // 3. Valid ReinitializeDevice must increment reinitialization_count and preserve total_devices.
  auto fidl_reinit =
      CallHciInterface<fuchsia_hardware_usb_hci::UsbHciInterface::ReinitializeDevice>(
          [](auto& client) { return client->ReinitializeDevice(1); });
  ASSERT_TRUE(fidl_reinit.is_ok());
  EXPECT_EQ(ReadBusUintProperty("reinitialization_count"), 1u);
  EXPECT_EQ(ReadBusUintProperty("total_devices"), 1u);

  // 4. Fatal descriptor error during AddDevice must be tracked on root/usb_bus.
  driver_test_.RunInEnvironmentTypeContext(
      [](Environment& env) { env.hci().SetErrorState(ZX_ERR_IO); });
  auto failed_add = CallHciInterface<fuchsia_hardware_usb_hci::UsbHciInterface::AddDevice>(
      [](auto& client) { return client->AddDevice(2, 0, fdescriptor::UsbSpeed::kFull); });
  driver_test_.RunInEnvironmentTypeContext(
      [](Environment& env) { env.hci().SetErrorState(ZX_OK); });
  ASSERT_TRUE(failed_add.is_error());
  EXPECT_EQ(failed_add.error_value(), ZX_ERR_IO);

  EXPECT_EQ(ReadBusUintProperty("descriptor_errors"), 1u);
  EXPECT_EQ(ReadBusUintProperty("enumeration_failures"), 1u);
  EXPECT_NULL(ReadInspect().GetByPath({"usb_bus", "devices", "2"}));
}

TEST_F(BusTest, LazyCallbackQueueDepth) {
  AddDeviceFidl(1, 0, fdescriptor::UsbSpeed::kFull);
  fbl::RefPtr<UsbDevice> dev = GetDevice(1);
  ASSERT_NOT_NULL(dev);
  auto release_dev = fit::defer([&] { ReleaseDevice(std::move(dev)); });

  const size_t parent_req_size = dev->UsbGetRequestSize();
  std::optional<usb::Request<>> req1;
  std::optional<usb::Request<>> req2;
  std::optional<usb::Request<>> req3;
  ASSERT_OK(usb::Request<>::Alloc(&req1, 0, 1, parent_req_size));
  ASSERT_OK(usb::Request<>::Alloc(&req2, 0, 1, parent_req_size));
  ASSERT_OK(usb::Request<>::Alloc(&req3, 0, 1, parent_req_size));

  struct CallbackState {
    size_t parent_req_size;
    libsync::Completion cb1_entered;
    libsync::Completion unblock_cb1;
    libsync::Completion cb2_done;
    libsync::Completion cb3_done;
  } state{.parent_req_size = parent_req_size};

  auto unblock_guard = fit::defer([&] { state.unblock_cb1.Signal(); });

  usb_request_complete_callback_t cb1 = {
      .callback = [](void* ctx, usb_request_t* req) {
        auto* s = static_cast<CallbackState*>(ctx);
        usb::Request<> owned(req, s->parent_req_size);
        s->cb1_entered.Signal();
        s->unblock_cb1.Wait();
      },
      .ctx = &state,
  };
  usb_request_complete_callback_t cb2 = {
      .callback = [](void* ctx, usb_request_t* req) {
        auto* s = static_cast<CallbackState*>(ctx);
        usb::Request<> owned(req, s->parent_req_size);
        s->cb2_done.Signal();
      },
      .ctx = &state,
  };
  usb_request_complete_callback_t cb3 = {
      .callback = [](void* ctx, usb_request_t* req) {
        auto* s = static_cast<CallbackState*>(ctx);
        usb::Request<> owned(req, s->parent_req_size);
        s->cb3_done.Signal();
      },
      .ctx = &state,
  };

  dev->UsbRequestQueue(req1->take(), &cb1);
  dev->UsbRequestQueue(req2->take(), &cb2);
  dev->UsbRequestQueue(req3->take(), &cb3);

  auto pending = driver_test_.RunInEnvironmentTypeContext<usb::BorrowedRequestQueue<void>>(
      [](Environment& env) { return env.hci().pending_requests(); });

  auto p1 = pending.pop();
  auto p2 = pending.pop();
  auto p3 = pending.pop();
  ASSERT_TRUE(p1.has_value());
  ASSERT_TRUE(p2.has_value());
  ASSERT_TRUE(p3.has_value());

  // Complete request 1 and wait until the callback dispatcher is stalled inside cb1.
  p1->Complete(ZX_OK, 0);
  state.cb1_entered.Wait();

  // Complete requests 2 and 3 while cb1 holds the callback dispatcher; both remain queued.
  p2->Complete(ZX_OK, 0);
  p3->Complete(ZX_OK, 0);

  EXPECT_EQ(ReadDeviceUintProperty(1, "callback_queue_depth"), 2u);
  EXPECT_EQ(ReadDeviceUintProperty(1, "max_callback_queue_depth"), 2u);

  // Unblock cb1 and wait for the queued completions to drain.
  state.unblock_cb1.Signal();
  state.cb2_done.Wait();
  state.cb3_done.Wait();

  EXPECT_EQ(ReadDeviceUintProperty(1, "callback_queue_depth"), 0u);
  EXPECT_EQ(ReadDeviceUintProperty(1, "max_callback_queue_depth"), 2u);
}

}  // namespace usb_bus
