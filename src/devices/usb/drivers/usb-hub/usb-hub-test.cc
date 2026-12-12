// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/usb-hub/usb-hub.h"

#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fuchsia/hardware/usb/hub/c/banjo.h>
#include <fuchsia/hardware/usb/request/c/banjo.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/driver/compat/cpp/device_server.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/driver/testing/cpp/scoped_global_logger.h>
#include <lib/fit/defer.h>
#include <lib/stdcompat/span.h>
#include <lib/zx/clock.h>
#include <lib/zx/thread.h>
#include <lib/zx/time.h>
#include <string.h>
#include <unistd.h>
#include <zircon/process.h>
#include <zircon/rights.h>
#include <zircon/syscalls/object.h>
#include <zircon/time.h>

#include <array>
#include <atomic>
#include <cstring>
#include <functional>
#include <thread>
#include <variant>

#include <fbl/condition_variable.h>
#include <fbl/ref_ptr.h>
#include <usb/descriptors.h>
#include <zxtest/zxtest.h>

#include "src/devices/usb/drivers/usb-hub/fake-device.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace {
template <EmulationMode mode>
class UsbHubEnvironment : public fdf_testing::Environment {
 public:
  UsbHubEnvironment() : device_(mode) {}

  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    async_dispatcher_t* dispatcher = fdf::Dispatcher::GetCurrent()->async_dispatcher();

    usb_protocol_t usb_proto;
    usb_bus_protocol_t bus_proto;
    if (zx_status_t status = device_.GetProtocol(ZX_PROTOCOL_USB, &usb_proto); status != ZX_OK) {
      return zx::error(status);
    }
    if (zx_status_t status = device_.GetProtocol(ZX_PROTOCOL_USB_BUS, &bus_proto);
        status != ZX_OK) {
      return zx::error(status);
    }

    compat::DeviceServer::BanjoConfig config{ZX_PROTOCOL_USB};
    config.callbacks[ZX_PROTOCOL_USB] = [usb_proto]() {
      return compat::DeviceServer::GenericProtocol{
          .ops = usb_proto.ops,
          .ctx = usb_proto.ctx,
      };
    };
    config.callbacks[ZX_PROTOCOL_USB_BUS] = [bus_proto]() {
      return compat::DeviceServer::GenericProtocol{
          .ops = bus_proto.ops,
          .ctx = bus_proto.ctx,
      };
    };
    device_server_.Initialize(component::kDefaultInstance, std::nullopt, std::move(config));
    return zx::make_result(device_server_.Serve(dispatcher, &to_driver_vfs));
  }

  FakeDevice& fake_device() { return device_; }

 private:
  FakeDevice device_;
  compat::DeviceServer device_server_;
};

template <EmulationMode mode>
class UsbHubTestConfig final {
 public:
  using DriverType = usb_hub::UsbHubDevice;
  using EnvironmentType = UsbHubEnvironment<mode>;
};

template <EmulationMode mode>
class UsbHarness : public zxtest::Test {
 public:
  void SetUp() override {
    ConfigureFake();
    ASSERT_OK(driver_test_.StartDriver());
    driver_test_.RunInDriverContext(
        [this](usb_hub::UsbHubDevice& driver) { hub_device_ = &driver; });
    fake_device()->InitComplete();

    auto& queue = fake_device()->GetStateChangeQueue();
    bool powered_on = false;
    bool initialized = false;
    while (!(powered_on && initialized)) {
      auto entry = queue.Wait();
      switch (entry->type) {
        case OperationType::kPowerOnEvent:
          powered_on = true;
          break;
        case OperationType::kInitCompleteEvent:
          initialized = true;
          break;
        default:
          abort();
      }
    }
  }

  fit::deferred_callback StartDispatching() {
    dispatching_ = true;
    fake_device()->GetStateChangeQueue().StartThread(
        fit::bind_member(this, &UsbHarness::DispatchThread));
    return fit::defer_callback([this] { StopDispatching(); });
  }

  void SetConnectCallback(fit::function<zx_status_t(uint32_t port, usb_speed_t speed)> callback) {
    connect_callback_ = std::move(callback);
  }

  void DispatchThread() {
    while (dispatching_) {
      auto entry = fake_device()->GetStateChangeQueue().Wait();
      switch (entry->type) {
        case OperationType::kUsbBusDeviceAdded:
          entry->status = connect_callback_(entry->port, entry->speed);
          Complete(std::move(entry));
          break;
        case OperationType::kUsbBusDeviceRemoved:
          entry->status = connect_callback_(entry->port, -1);
          Complete(std::move(entry));
          break;
        case OperationType::kExitEventLoop:
          return;
        default:
          abort();
      }
    }
  }

  void ConnectDevice(uint8_t port, usb_speed_t speed) { fake_device()->ConnectDevice(port, speed); }

  void DisconnectDevice(uint8_t port) { fake_device()->DisconnectDevice(port); }

  zx_status_t ResetPort(uint8_t port) { return fake_device()->ResetPort(port); }

  bool ResetPending(uint8_t port) { return fake_device()->ResetPending(port); }

  void Interrupt() { fake_device()->Interrupt(); }

  // Triggers an interrupt and waits until the next interrupt request parks,
  // returning the new observed park count.
  uint32_t InterruptAndWaitUntilParked(uint32_t parked_before) {
    fake_device()->WaitForInterruptParked(parked_before);
    Interrupt();
    return fake_device()->WaitForInterruptParked(parked_before + 1);
  }

  usb_hub::UsbHubDevice* device() { return hub_device_; }

  zx_status_t ShutdownDriver() { return hub_device_->Shutdown(); }

  FakeDevice* fake_device() {
    FakeDevice* ptr = nullptr;
    driver_test_.RunInEnvironmentTypeContext(
        [&ptr](UsbHubEnvironment<mode>& env) { ptr = &env.fake_device(); });
    return ptr;
  }

  void UnbindDevice() {
    if (unbound_) {
      return;
    }
    unbound_ = true;
    ASSERT_OK(driver_test_.StopDriver());
    EXPECT_EQ(fake_device()->cancel_all_count(), 1u);
    hub_device_ = nullptr;
    // Destroy the hub first so a still-pending interrupt request completes
    // after UsbHubDevice has been destroyed.
    driver_test_.ShutdownAndDestroyDriver();
    fake_device()->Unplug();
  }

  void TearDown() override { UnbindDevice(); }

 protected:
  // Runs before the hub binds so a harness can override fake descriptors.
  virtual void ConfigureFake() {}

 private:
  void StopDispatching() {
    dispatching_ = false;
    fake_device()->GetStateChangeQueue().Insert(MakeSyncEntry(OperationType::kExitEventLoop));
    fake_device()->GetStateChangeQueue().Join();
  }
  bool unbound_ = false;
  usb_hub::UsbHubDevice* hub_device_ = nullptr;
  fdf_testing::BackgroundDriverTest<UsbHubTestConfig<mode>> driver_test_;
  std::atomic_bool dispatching_ = false;
  fit::function<zx_status_t(uint32_t port, usb_speed_t speed)> connect_callback_;
};

// The SyntheticHarness tests currently assume Start() has not been invoked.
class SyntheticHarness : public zxtest::Test {
 public:
  void SetUp() override {
    device_.emplace(EmulationMode::Smays);
    device_->SetSynthetic(true);

    usb_protocol_t usb_proto;
    ASSERT_OK(device_->GetProtocol(ZX_PROTOCOL_USB, &usb_proto));

    hub_device_ = std::make_unique<usb_hub::UsbHubDevice>(ddk::UsbProtocolClient(&usb_proto));
  }

  void SetRequestCallback(
      fit::function<void(usb_request_t*, usb_request_complete_callback_t)> callback) {
    device_->SetRequestCallback(std::move(callback));
  }

  usb_hub::UsbHubDevice* device() { return hub_device_.get(); }

  void TearDown() override { hub_device_.reset(); }

 private:
  fdf_testing::ScopedGlobalLogger logger_;
  std::optional<FakeDevice> device_;
  std::unique_ptr<usb_hub::UsbHubDevice> hub_device_;
};

class SmaysHarness : public UsbHarness<EmulationMode::Smays> {
 public:
};

class UnbrandedHarness : public UsbHarness<EmulationMode::Unbranded> {
 public:
};

TEST_F(SmaysHarness, Usb2Hub) {
  auto dispatcher = StartDispatching();
  // Enumeration might not happen in port order.
  // See USB 2.0 specification revision 2.0 section 9.1.2.
  sync_completion_t enum_complete;
  uint8_t port_bitmask = 7;
  usb_speed_t speeds[] = {USB_SPEED_HIGH, USB_SPEED_LOW, USB_SPEED_FULL};

  SetConnectCallback([&enum_complete, &speeds, &port_bitmask](uint32_t port, usb_speed_t speed) {
    ZX_ASSERT((speed - 1) < std::size(speeds));
    ZX_ASSERT(speed < sizeof(int));
    if ((speed != speeds[port - 1])) {
      return ZX_ERR_INVALID_ARGS;
    }
    if (!(port_bitmask & (1 << (port - 1)))) {
      return ZX_ERR_INVALID_ARGS;
    }
    port_bitmask &= ~(1 << (port - 1));
    if (!port_bitmask) {
      sync_completion_signal(&enum_complete);
    }
    return ZX_OK;
  });

  ConnectDevice(0, USB_SPEED_HIGH);
  ConnectDevice(1, USB_SPEED_LOW);
  ConnectDevice(2, USB_SPEED_FULL);
  Interrupt();
  sync_completion_wait(&enum_complete, ZX_TIME_INFINITE);
  sync_completion_t disconnect_complete;
  // Disconnect ordering doesn't matter (can happen in any order).
  uint8_t port_remove_bitmask = 7;
  SetConnectCallback([&](uint32_t port, usb_speed_t speed) {
    if ((speed != static_cast<usb_speed_t>(-1))) {
      return ZX_ERR_INVALID_ARGS;
    }
    port_remove_bitmask &= ~(1 << (port - 1));
    if (port_remove_bitmask == 0) {
      sync_completion_signal(&disconnect_complete);
    }
    return ZX_OK;
  });
  DisconnectDevice(0);
  DisconnectDevice(1);
  DisconnectDevice(2);
  Interrupt();
  sync_completion_wait(&disconnect_complete, ZX_TIME_INFINITE);
  ASSERT_OK(ResetPort(1));
  ASSERT_TRUE(ResetPending(1));
}

TEST_F(UnbrandedHarness, Usb3Hub) {
  auto dispatcher = StartDispatching();
  sync_completion_t enum_complete;
  sync_completion_reset(&enum_complete);
  uint8_t port_bitmask = 7;
  SetConnectCallback([&](uint32_t port, usb_speed_t speed) {
    if (speed != USB_SPEED_SUPER) {
      return ZX_ERR_INVALID_ARGS;
    }
    if (!(port_bitmask & (1 << (port - 1)))) {
      return ZX_ERR_INVALID_ARGS;
    }
    port_bitmask &= ~(1 << (port - 1));
    if (!port_bitmask) {
      sync_completion_signal(&enum_complete);
    }
    return ZX_OK;
  });

  ConnectDevice(0, USB_SPEED_SUPER);
  ConnectDevice(1, USB_SPEED_SUPER);
  ConnectDevice(2, USB_SPEED_SUPER);
  Interrupt();
  sync_completion_wait(&enum_complete, ZX_TIME_INFINITE);
  sync_completion_t disconnect_complete;
  // Disconnect ordering doesn't matter (can happen in any order).
  uint8_t port_remove_bitmask = 7;
  SetConnectCallback([&](uint32_t port, usb_speed_t speed) {
    if ((speed != static_cast<usb_speed_t>(-1))) {
      return ZX_ERR_INVALID_ARGS;
    }
    port_remove_bitmask &= ~(1 << (port - 1));
    if (port_remove_bitmask == 0) {
      sync_completion_signal(&disconnect_complete);
    }
    return ZX_OK;
  });
  DisconnectDevice(0);
  DisconnectDevice(1);
  DisconnectDevice(2);
  Interrupt();
  sync_completion_wait(&disconnect_complete, ZX_TIME_INFINITE);
  ASSERT_OK(ResetPort(1));
  ASSERT_TRUE(ResetPending(1));
}

TEST_F(UnbrandedHarness, Usb3HubReenumerate) {
  auto dispatcher = StartDispatching();
  sync_completion_t enum_complete;
  sync_completion_reset(&enum_complete);
  uint8_t port_bitmask = 7;
  SetConnectCallback([&](uint32_t port, usb_speed_t speed) {
    if (speed != USB_SPEED_SUPER) {
      return ZX_ERR_INVALID_ARGS;
    }
    if (!(port_bitmask & (1 << (port - 1)))) {
      return ZX_ERR_INVALID_ARGS;
    }
    port_bitmask &= ~(1 << (port - 1));
    if (!port_bitmask) {
      sync_completion_signal(&enum_complete);
    }
    return ZX_OK;
  });

  ConnectDevice(0, USB_SPEED_SUPER);
  ConnectDevice(1, USB_SPEED_SUPER);
  ConnectDevice(2, USB_SPEED_SUPER);
  Interrupt();
  sync_completion_wait(&enum_complete, ZX_TIME_INFINITE);

  // Re-enumerate port 0.
  sync_completion_t reenum_complete;
  sync_completion_reset(&reenum_complete);
  bool port0_enumerated = true;
  SetConnectCallback([&](uint32_t port, usb_speed_t speed) {
    if (port0_enumerated) {
      port0_enumerated = false;
      return speed == static_cast<usb_speed_t>(-1) ? ZX_OK : ZX_ERR_INVALID_ARGS;
    }

    sync_completion_signal(&reenum_complete);
    return speed == USB_SPEED_SUPER ? ZX_OK : ZX_ERR_INVALID_ARGS;
  });

  ConnectDevice(0, USB_SPEED_SUPER);
  Interrupt();
  sync_completion_wait(&reenum_complete, ZX_TIME_INFINITE);

  sync_completion_t disconnect_complete;
  // Disconnect ordering doesn't matter (can happen in any order).
  uint8_t port_remove_bitmask = 7;
  SetConnectCallback([&](uint32_t port, usb_speed_t speed) {
    if ((speed != static_cast<usb_speed_t>(-1))) {
      return ZX_ERR_INVALID_ARGS;
    }
    port_remove_bitmask &= ~(1 << (port - 1));
    if (port_remove_bitmask == 0) {
      sync_completion_signal(&disconnect_complete);
    }
    return ZX_OK;
  });
  DisconnectDevice(0);
  DisconnectDevice(1);
  DisconnectDevice(2);
  Interrupt();
  sync_completion_wait(&disconnect_complete, ZX_TIME_INFINITE);
  ASSERT_OK(ResetPort(1));
  ASSERT_TRUE(ResetPending(1));
}

TEST_F(UnbrandedHarness, UnbindHubDisconnects) {
  auto dispatcher = StartDispatching();
  sync_completion_t enum_complete;
  sync_completion_reset(&enum_complete);
  uint8_t port_bitmask = 7;
  SetConnectCallback([&](uint32_t port, usb_speed_t speed) {
    if (speed != USB_SPEED_SUPER) {
      return ZX_ERR_INVALID_ARGS;
    }
    if (!(port_bitmask & (1 << (port - 1)))) {
      return ZX_ERR_INVALID_ARGS;
    }
    port_bitmask &= ~(1 << (port - 1));
    if (!port_bitmask) {
      sync_completion_signal(&enum_complete);
    }
    return ZX_OK;
  });

  ConnectDevice(0, USB_SPEED_SUPER);
  ConnectDevice(1, USB_SPEED_SUPER);
  ConnectDevice(2, USB_SPEED_SUPER);
  Interrupt();
  sync_completion_wait(&enum_complete, ZX_TIME_INFINITE);
  sync_completion_t disconnect_complete;
  // Disconnect ordering doesn't matter (can happen in any order).
  uint8_t port_remove_bitmask = 7;
  SetConnectCallback([&](uint32_t port, usb_speed_t speed) {
    if ((speed != static_cast<usb_speed_t>(-1))) {
      return ZX_ERR_INVALID_ARGS;
    }
    port_remove_bitmask &= ~(1 << (port - 1));
    if (port_remove_bitmask == 0) {
      sync_completion_signal(&disconnect_complete);
    }
    return ZX_OK;
  });

  ASSERT_OK(ShutdownDriver());
  sync_completion_wait(&disconnect_complete, ZX_TIME_INFINITE);
}

TEST_F(SyntheticHarness, SetFeature) {
  auto dev = device();
  bool ran = false;
  constexpr uint8_t kRequestType = fdescriptor::EndpointDirection::kOut |
                                   fdescriptor::RequestType::kStandard |
                                   fdescriptor::RequestRecipient::kOther;
  SetRequestCallback([&](usb_request_t* request, usb_request_complete_callback_t completion) {
    ASSERT_EQ(request->setup.bm_request_type, kRequestType);
    ASSERT_EQ(request->setup.b_request,
              fidl::ToUnderlying(fdescriptor::StandardRequest::kSetFeature));
    ASSERT_EQ(request->setup.w_index, 2);
    ran = true;
    usb_request_complete(request, ZX_OK, 0, &completion);
  });
  ASSERT_OK(dev->SetFeature(kRequestType, 7, 2));
  ASSERT_TRUE(ran);
}

TEST_F(SyntheticHarness, ClearFeature) {
  auto dev = device();
  bool ran = false;
  constexpr uint8_t kRequestType = fdescriptor::EndpointDirection::kOut |
                                   fdescriptor::RequestType::kStandard |
                                   fdescriptor::RequestRecipient::kOther;
  SetRequestCallback([&](usb_request_t* request, usb_request_complete_callback_t completion) {
    ASSERT_EQ(request->setup.bm_request_type, kRequestType);
    ASSERT_EQ(request->setup.b_request,
              fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature));
    ASSERT_EQ(request->setup.w_index, 2);
    ran = true;
    usb_request_complete(request, ZX_OK, 0, &completion);
  });
  ASSERT_OK(dev->ClearFeature(kRequestType, 7, 2));
  ASSERT_TRUE(ran);
}

TEST_F(SyntheticHarness, GetPortStatus) {
  auto dev = device();
  // Run through all 127 permutations of port configuration states
  // and ensure we set the correct bits for each one.
  for (uint16_t i = 0; i < 127; i++) {
    uint16_t features_cleared = 0;
    SetRequestCallback([&](usb_request_t* request, usb_request_complete_callback_t completion) {
      switch (request->setup.bm_request_type) {
        case kClassPortIn: {
          usb_port_status_t* stat;
          usb_request_mmap(request, reinterpret_cast<void**>(&stat));
          stat->w_port_change = i;
          usb_request_complete(request, ZX_OK, sizeof(usb_port_status_t), &completion);
          return;
        } break;
        case kClassPortOut: {
          switch (request->setup.w_value) {
            case USB_FEATURE_C_PORT_CONNECTION:
              features_cleared |= USB_C_PORT_CONNECTION;
              break;
            case USB_FEATURE_C_PORT_ENABLE:
              features_cleared |= USB_C_PORT_ENABLE;
              break;
            case USB_FEATURE_C_PORT_SUSPEND:
              features_cleared |= USB_C_PORT_SUSPEND;
              break;
            case USB_FEATURE_C_PORT_OVER_CURRENT:
              features_cleared |= USB_C_PORT_OVER_CURRENT;
              break;
            case USB_FEATURE_C_PORT_RESET:
              features_cleared |= USB_C_PORT_RESET;
              break;
            case USB_FEATURE_C_BH_PORT_RESET:
              features_cleared |= USB_C_BH_PORT_RESET;
              break;
            case USB_FEATURE_C_PORT_LINK_STATE:
              features_cleared |= USB_C_PORT_LINK_STATE;
              break;
            case USB_FEATURE_C_PORT_CONFIG_ERROR:
              features_cleared |= USB_C_PORT_CONFIG_ERROR;
              break;
          }
        } break;
        default:
          ASSERT_TRUE(false);
      }
      usb_request_complete(request, ZX_OK, 0, &completion);
    });
    auto result = dev->GetPortStatus(usb_hub::PortNumber(static_cast<uint8_t>(i)));
    usb_port_status_t port_status = result.value();
    ASSERT_EQ(port_status.w_port_change, i);
    ASSERT_EQ(features_cleared, i);
  }
}

// This test checks that GetUsbHubDescriptor will fail on invalid sized descriptors
TEST_F(SyntheticHarness, BadDescriptorTest) {
  auto dev = device();
  SetRequestCallback([&](usb_request_t* request, usb_request_complete_callback_t completion) {
    usb_device_descriptor_t* devdesc;
    usb_request_mmap(request, reinterpret_cast<void**>(&devdesc));
    devdesc->b_length = sizeof(usb_device_descriptor_t);
    usb_request_complete(request, ZX_OK, sizeof(usb_descriptor_header_t), &completion);
  });
  auto result = dev->GetUsbHubDescriptor(0);
  ASSERT_EQ(result.error_value(), ZX_ERR_IO_REFUSED);

  SetRequestCallback([&](usb_request_t* request, usb_request_complete_callback_t completion) {
    usb_device_descriptor_t* devdesc;
    usb_request_mmap(request, reinterpret_cast<void**>(&devdesc));
    devdesc->b_length = sizeof(usb_device_descriptor_t);
    usb_request_complete(request, ZX_OK, sizeof(usb_hub_descriptor_t), &completion);
  });
  result = dev->GetUsbHubDescriptor(0);
  ASSERT_EQ(result.error_value(), ZX_ERR_BUFFER_TOO_SMALL);
}

TEST_F(SyntheticHarness, ExceedsStructCapacityTest) {
  auto dev = device();
  SetRequestCallback([&](usb_request_t* request, usb_request_complete_callback_t completion) {
    usb_hub_descriptor_t* hubdesc;
    usb_request_mmap(request, reinterpret_cast<void**>(&hubdesc));
    hubdesc->b_desc_length = 30;
    hubdesc->b_nbr_ports = 128;
    usb_request_complete(request, ZX_OK, 30, &completion);
  });
  auto result = dev->GetUsbHubDescriptor(0);
  ASSERT_EQ(result.error_value(), ZX_ERR_BUFFER_TOO_SMALL);
}

TEST_F(SyntheticHarness, MismatchedHubDescriptorLengthTest) {
  auto dev = device();
  SetRequestCallback([&](usb_request_t* request, usb_request_complete_callback_t completion) {
    usb_hub_descriptor_t* hubdesc;
    usb_request_mmap(request, reinterpret_cast<void**>(&hubdesc));
    hubdesc->b_desc_length = 20;  // Claims 20 bytes, but request_size is 9 bytes
    hubdesc->b_nbr_ports = 4;
    usb_request_complete(request, ZX_OK, 9, &completion);
  });
  auto result = dev->GetUsbHubDescriptor(0);
  ASSERT_EQ(result.error_value(), ZX_ERR_BUFFER_TOO_SMALL);
}

TEST_F(SyntheticHarness, GoodDescriptorTest) {
  auto dev = device();
  SetRequestCallback([&](usb_request_t* request, usb_request_complete_callback_t completion) {
    usb_device_descriptor_t* devdesc;
    usb_request_mmap(request, reinterpret_cast<void**>(&devdesc));
    devdesc->b_length = sizeof(usb_hub_descriptor_t);
    usb_request_complete(request, ZX_OK, sizeof(usb_hub_descriptor_t), &completion);
  });
  auto result =
      dev->GetUsbHubDescriptor(fidl::ToUnderlying(fdescriptor::DescriptorType::kHubSuperSpeed));
  ASSERT_OK(result);

  SetRequestCallback([&](usb_request_t* request, usb_request_complete_callback_t completion) {
    usb_hub_descriptor_t* hubdesc;
    usb_request_mmap(request, reinterpret_cast<void**>(&hubdesc));
    hubdesc->b_desc_length = 9;
    hubdesc->b_nbr_ports = 4;
    usb_request_complete(request, ZX_OK, 9, &completion);
  });
  result = dev->GetUsbHubDescriptor(0);
  ASSERT_OK(result);
}

TEST_F(SyntheticHarness, ControlInErrorPropagationTest) {
  auto dev = device();
  SetRequestCallback([&](usb_request_t* request, usb_request_complete_callback_t completion) {
    usb_request_complete(request, ZX_ERR_IO, 0, &completion);
  });
  auto result = dev->GetUsbHubDescriptor(0);
  ASSERT_TRUE(result.is_error());
  ASSERT_EQ(result.error_value(), ZX_ERR_IO);
}

class InitErrorHarness : public zxtest::Test {
 public:
  void TearDown() override {
    driver_test_.ShutdownAndDestroyDriver();
    ASSERT_EQ(fake_device()->cancel_all_count(), expected_cancel_all_count_);
    fake_device()->Unplug();
  }

  zx::result<> StartDriver() { return driver_test_.StartDriver(); }

  void set_expected_cancel_all_count(uint32_t count) { expected_cancel_all_count_ = count; }
  FakeDevice* fake_device() {
    FakeDevice* ptr = nullptr;
    driver_test_.RunInEnvironmentTypeContext(
        [&ptr](UsbHubEnvironment<EmulationMode::Smays>& env) { ptr = &env.fake_device(); });
    return ptr;
  }

 private:
  fdf_testing::BackgroundDriverTest<UsbHubTestConfig<EmulationMode::Smays>> driver_test_;
  uint32_t expected_cancel_all_count_ = 0;
};

TEST_F(InitErrorHarness, StartFailsWhenNoInterruptEndpoint) {
  // Configuration descriptor with three hub interfaces: one with b_num_endpoints == 0, one with a
  // single Bulk IN endpoint (exercising !usb_ep_is_int), and one with a single Interrupt OUT
  // endpoint (exercising !usb_ep_is_in).
  static constexpr uint8_t kNoEndpointHubDescriptor[] = {
      9, 2, 50,   0, 3, 1, 0,  224, 50,  // Configuration descriptor (3 interfaces, 50 bytes)
      9, 4, 0,    0, 0, 9, 0,  0,   0,   // Interface 0 (b_num_endpoints = 0)
      9, 4, 1,    0, 1, 9, 0,  0,   0,   // Interface 1 (b_num_endpoints = 1)
      7, 5, 0x81, 2, 8, 0, 0,            // Bulk IN endpoint (0x81, bm_attributes = 2)
      9, 4, 2,    0, 1, 9, 0,  0,   0,   // Interface 2 (b_num_endpoints = 1)
      7, 5, 0x01, 3, 8, 0, 12,           // Interrupt OUT endpoint (0x01, bm_attributes = 3)
  };
  fake_device()->SetDescriptorOverride(
      cpp20::span(kNoEndpointHubDescriptor, sizeof(kNoEndpointHubDescriptor)));

  zx::result result = StartDriver();
  ASSERT_EQ(result.status_value(), ZX_ERR_IO);
  ASSERT_EQ(fake_device()->configure_hub_seq(), 0u);
  ASSERT_EQ(fake_device()->enable_endpoint_seq(), 0u);
  ASSERT_EQ(fake_device()->power_on_seq(), 0u);
}

TEST_F(InitErrorHarness, StartFailsWhenConfigureHubFails) {
  fake_device()->SetConfigureHubStatus(ZX_ERR_IO);
  set_expected_cancel_all_count(1u);

  zx::result result = StartDriver();
  ASSERT_EQ(result.status_value(), ZX_ERR_IO);
  ASSERT_GT(fake_device()->enable_endpoint_seq(), 0u);
  ASSERT_GT(fake_device()->set_hub_interface_seq(), fake_device()->enable_endpoint_seq());
  ASSERT_GT(fake_device()->configure_hub_seq(), fake_device()->set_hub_interface_seq());
  ASSERT_EQ(fake_device()->power_on_seq(), 0u);
}

TEST_F(InitErrorHarness, StartFailsWhenEnableEndpointFails) {
  fake_device()->SetEnableEndpointStatus(ZX_ERR_IO_REFUSED);

  zx::result result = StartDriver();
  ASSERT_EQ(result.status_value(), ZX_ERR_IO_REFUSED);
  ASSERT_GT(fake_device()->enable_endpoint_seq(), 0u);
  ASSERT_EQ(fake_device()->set_hub_interface_seq(), 0u);
  ASSERT_EQ(fake_device()->configure_hub_seq(), 0u);
  ASSERT_EQ(fake_device()->power_on_seq(), 0u);
}

TEST_F(SmaysHarness, StopCompletesWhenCancelAllFails) {
  // SmaysHarness::TearDown() invokes StopDriver(), verifying that Stop() still completes even when
  // CancelAll() returns an error.
  fake_device()->SetCancelAllStatus(ZX_ERR_IO);
}

TEST_F(SmaysHarness, FailedDeviceAddedDisablesPortClearsTtBufferAndContinuesEnumeration) {
  auto dispatcher = StartDispatching();
  sync_completion_t enum_complete;
  uint8_t attempted_ports = 0;

  // Port 1 (Low-Speed) and Port 2 (High-Speed) fail DeviceAdded; Port 3 (Full-Speed) succeeds.
  // Because HandleResetComplete disables the port and clears the TT buffer before calling
  // EnumerateNext, Ports 1 and 2 have already finished cleanup by the time Port 3 runs.
  SetConnectCallback([&](uint32_t port, usb_speed_t speed) {
    attempted_ports |= static_cast<uint8_t>(1u << (port - 1));
    if (port == 1) {
      ZX_ASSERT(speed == USB_SPEED_LOW);
      return ZX_ERR_IO;
    }
    if (port == 2) {
      ZX_ASSERT(speed == USB_SPEED_HIGH);
      return ZX_ERR_IO;
    }
    ZX_ASSERT(port == 3);
    ZX_ASSERT(speed == USB_SPEED_FULL);
    ZX_ASSERT(attempted_ports == 0b111);
    sync_completion_signal(&enum_complete);
    return ZX_OK;
  });

  ConnectDevice(0, USB_SPEED_LOW);
  ConnectDevice(1, USB_SPEED_HIGH);
  ConnectDevice(2, USB_SPEED_FULL);
  Interrupt();
  ASSERT_OK(sync_completion_wait(&enum_complete, ZX_TIME_INFINITE));

  ASSERT_EQ(fake_device()->clear_port_enable_count(), 2u);
  ASSERT_FALSE(fake_device()->PortEnabled(0));
  ASSERT_EQ(fake_device()->PortChangeMask(0), 0u);
  ASSERT_FALSE(fake_device()->PortEnabled(1));
  ASSERT_EQ(fake_device()->PortChangeMask(1), 0u);
  ASSERT_TRUE(fake_device()->PortEnabled(2));

  // CLEAR_TT_BUFFER should be issued only for the failed Low-Speed port (EP0 OUT 0x0000 and EP0 IN
  // 0x8000 on Single-TT wIndex=1), not for the failed High-Speed port.
  auto tt_calls = fake_device()->GetClearTtBufferCalls();
  ASSERT_EQ(tt_calls.size(), 2u);
  ASSERT_EQ(tt_calls[0].value, 0x0000u);
  ASSERT_EQ(tt_calls[0].index, 1u);
  ASSERT_EQ(tt_calls[1].value, 0x8000u);
  ASSERT_EQ(tt_calls[1].index, 1u);

  // Disconnecting all three ports should only invoke DeviceRemoved for Port 3 (the only port whose
  // DeviceAdded succeeded).
  sync_completion_t disconnect_complete;
  uint32_t removed_ports_mask = 0;
  SetConnectCallback([&](uint32_t port, usb_speed_t speed) {
    ZX_ASSERT(speed == static_cast<usb_speed_t>(-1));
    removed_ports_mask |= (1u << (port - 1));
    sync_completion_signal(&disconnect_complete);
    return ZX_OK;
  });
  DisconnectDevice(0);
  DisconnectDevice(1);
  DisconnectDevice(2);
  Interrupt();
  ASSERT_OK(sync_completion_wait(&disconnect_complete, ZX_TIME_INFINITE));
  ASSERT_EQ(removed_ports_mask, 0b100u);
}

TEST_F(UnbrandedHarness, SuperSpeedFailedDeviceAddedDoesNotClearPortEnable) {
  auto dispatcher = StartDispatching();
  sync_completion_t enum_complete;

  // Connect Port 1 and Port 2 so that when Port 2's connect callback runs via EnumerateNext(),
  // Port 1's HandleResetComplete error-handling block has already finished.
  SetConnectCallback([&](uint32_t port, usb_speed_t speed) {
    ZX_ASSERT(speed == USB_SPEED_SUPER);
    if (port == 1) {
      return ZX_ERR_IO;
    }
    ZX_ASSERT(port == 2);
    sync_completion_signal(&enum_complete);
    return ZX_OK;
  });

  ConnectDevice(0, USB_SPEED_SUPER);
  ConnectDevice(1, USB_SPEED_SUPER);
  Interrupt();
  ASSERT_OK(sync_completion_wait(&enum_complete, ZX_TIME_INFINITE));

  // Per USB 3.2 section 10.16.2.4, SuperSpeed hubs do not support ClearPortFeature(PORT_ENABLE).
  ASSERT_EQ(fake_device()->clear_port_enable_count(), 0u);
  ASSERT_TRUE(fake_device()->PortEnabled(0));
  ASSERT_TRUE(fake_device()->PortEnabled(1));
  ASSERT_TRUE(fake_device()->GetClearTtBufferCalls().empty());

  // Disconnect both ports before stopping DispatchThread so TearDown's StopDriver() does not block
  // on state_change_queue_ when removing Port 2, and verify that DeviceRemoved is only invoked for
  // Port 2.
  sync_completion_t disconnect_complete;
  uint32_t removed_ports_mask = 0;
  SetConnectCallback([&](uint32_t port, usb_speed_t speed) {
    ZX_ASSERT(speed == static_cast<usb_speed_t>(-1));
    removed_ports_mask |= (1u << (port - 1));
    sync_completion_signal(&disconnect_complete);
    return ZX_OK;
  });
  DisconnectDevice(0);
  DisconnectDevice(1);
  Interrupt();
  ASSERT_OK(sync_completion_wait(&disconnect_complete, ZX_TIME_INFINITE));
  ASSERT_EQ(removed_ports_mask, 0b10u);
}

constexpr usb_speed_t kDisconnectedSpeed = ~usb_speed_t{0};

// Disconnecting a port clears link_active so reconnecting that port and
// tearing down the hub before HandleResetComplete() runs does not emit a
// second DeviceRemoved().
TEST_F(SmaysHarness, ReconnectedPortTeardownBeforeEnumerationDoesNotRemoveAgain) {
  sync_completion_t port1_removed;
  std::atomic<zx_status_t> shutdown_status = ZX_ERR_INTERNAL;
  std::atomic<uint32_t> port1_added_count = 0;
  std::atomic<uint32_t> port2_added_count = 0;
  std::atomic<uint32_t> port2_removed_count = 0;
  std::atomic<uint32_t> unexpected_port_calls = 0;

  SetConnectCallback([&](uint32_t port, usb_speed_t speed) {
    if (port == 1) {
      if (speed == kDisconnectedSpeed) {
        sync_completion_signal(&port1_removed);
      } else {
        port1_added_count++;
        // Shut down while port 2 is still in pending_enumeration_list_.
        shutdown_status = device()->Shutdown();
      }
      return ZX_OK;
    }
    if (port == 2) {
      if (speed == kDisconnectedSpeed) {
        port2_removed_count++;
      } else {
        port2_added_count++;
      }
      return ZX_OK;
    }
    unexpected_port_calls++;
    return ZX_ERR_INVALID_ARGS;
  });
  auto stop_dispatching = StartDispatching();
  auto unbind = fit::defer([&] { UnbindDevice(); });

  // Enumerate and disconnect port 2 once so PortStatus::Reset() runs.
  uint32_t parked = fake_device()->WaitForInterruptParked();
  ConnectDevice(1, USB_SPEED_HIGH);
  parked = InterruptAndWaitUntilParked(parked);
  ASSERT_EQ(port2_added_count.load(), 1u);

  DisconnectDevice(1);
  InterruptAndWaitUntilParked(parked);
  ASSERT_EQ(port2_removed_count.load(), 1u);

  // Reconnect port 2 behind port 1; DeviceAdded(1) triggers Shutdown() before
  // port 2 reaches HandleResetComplete().
  ConnectDevice(0, USB_SPEED_HIGH);
  ConnectDevice(1, USB_SPEED_HIGH);
  Interrupt();
  sync_completion_wait(&port1_removed, ZX_TIME_INFINITE);

  // Join InterruptCallback() so port 2's teardown has finished before checking
  // the counters.
  UnbindDevice();
  EXPECT_OK(shutdown_status.load());
  EXPECT_EQ(port1_added_count.load(), 1u);
  EXPECT_EQ(port2_added_count.load(), 1u);
  EXPECT_EQ(port2_removed_count.load(), 1u);
  EXPECT_EQ(unexpected_port_calls.load(), 0u);
}

// Tracks DeviceAdded/DeviceRemoved callbacks across a bitmask of 1-based hub
// ports and owns the state-change dispatcher so the hub is unbound while
// DispatchThread is still alive and DispatchThread is joined before any
// captured state is destroyed.
class HubPortTracker {
 public:
  HubPortTracker(SmaysHarness* harness, uint8_t allowed_ports_mask,
                 fit::function<void(uint32_t)> on_added = nullptr)
      : harness_(harness), allowed_ports_mask_(allowed_ports_mask), on_added_(std::move(on_added)) {
    harness_->SetConnectCallback([this](uint32_t port, usb_speed_t speed) {
      if (port == 0 || port > 4 || (allowed_ports_mask_ & (1u << (port - 1))) == 0) {
        unexpected_port_calls_++;
        return ZX_ERR_INVALID_ARGS;
      }
      const size_t idx = port - 1;
      if (speed == kDisconnectedSpeed) {
        removed_count_[idx]++;
        sync_completion_signal(&removed_[idx]);
        return ZX_OK;
      }
      added_count_[idx]++;
      if (on_added_) {
        on_added_(port);
      }
      sync_completion_signal(&added_[idx]);
      return ZX_OK;
    });
    dispatcher_ = harness_->StartDispatching();
  }

  HubPortTracker(const HubPortTracker&) = delete;
  HubPortTracker& operator=(const HubPortTracker&) = delete;

  ~HubPortTracker() { harness_->UnbindDevice(); }

  // Connects 1-based `port`, waits for enumeration, and waits until the next
  // interrupt request is parked, returning the observed park count.
  uint32_t ConnectAndWaitUntilParked(uint32_t port) {
    ZX_ASSERT(port >= 1 && port <= 4);
    FakeDevice* fake = harness_->fake_device();
    // Wait for SetUp()'s request to park; Interrupt() completes it and the
    // next pass parks again once enumeration finishes.
    const uint32_t parked_before = fake->WaitForInterruptParked();
    harness_->ConnectDevice(static_cast<uint8_t>(port - 1), USB_SPEED_HIGH);
    harness_->Interrupt();
    WaitAdded(port);
    return fake->WaitForInterruptParked(parked_before + 1);
  }

  void WaitAdded(uint32_t port) {
    ZX_ASSERT(port >= 1 && port <= 4);
    sync_completion_wait(&added_[port - 1], ZX_TIME_INFINITE);
  }
  void WaitRemoved(uint32_t port) {
    ZX_ASSERT(port >= 1 && port <= 4);
    sync_completion_wait(&removed_[port - 1], ZX_TIME_INFINITE);
  }
  bool IsAdded(uint32_t port) const {
    ZX_ASSERT(port >= 1 && port <= 4);
    return sync_completion_signaled(&added_[port - 1]);
  }
  uint32_t added_count(uint32_t port) const {
    ZX_ASSERT(port >= 1 && port <= 4);
    return added_count_[port - 1].load();
  }
  uint32_t removed_count(uint32_t port) const {
    ZX_ASSERT(port >= 1 && port <= 4);
    return removed_count_[port - 1].load();
  }
  uint32_t unexpected_port_calls() const { return unexpected_port_calls_.load(); }

 private:
  SmaysHarness* const harness_;
  const uint8_t allowed_ports_mask_;
  const fit::function<void(uint32_t)> on_added_;
  std::atomic<uint32_t> unexpected_port_calls_ = 0;
  std::array<std::atomic<uint32_t>, 4> added_count_{};
  std::array<std::atomic<uint32_t>, 4> removed_count_{};
  std::array<sync_completion_t, 4> added_;
  std::array<sync_completion_t, 4> removed_;
  // Declared last so ~HubPortTracker() runs while DispatchThread is alive, then
  // StopDispatching() joins DispatchThread before earlier members are freed.
  fit::deferred_callback dispatcher_;
};

// Single-port wrapper around HubPortTracker for port 4, the last port
// DisconnectAllPorts() tears down.
class Port4Tracker {
 public:
  explicit Port4Tracker(SmaysHarness* harness, fit::closure on_added = nullptr)
      : ports_(harness, /*allowed_ports_mask=*/0b1000,
               on_added
                   ? fit::function<void(uint32_t)>([cb = std::move(on_added)](uint32_t) { cb(); })
                   : nullptr) {}

  Port4Tracker(const Port4Tracker&) = delete;
  Port4Tracker& operator=(const Port4Tracker&) = delete;

  uint32_t ConnectAndWaitUntilParked() { return ports_.ConnectAndWaitUntilParked(4); }
  void WaitAdded() { ports_.WaitAdded(4); }
  void WaitRemoved() { ports_.WaitRemoved(4); }
  uint32_t added_count() const { return ports_.added_count(4); }
  uint32_t removed_count() const { return ports_.removed_count(4); }
  uint32_t unexpected_port_calls() const { return ports_.unexpected_port_calls(); }

 private:
  HubPortTracker ports_;
};

// InterruptCallback() handles a port change with its interrupt request in
// hand; a concurrent Shutdown() keeps it from queuing again.
TEST_F(SmaysHarness, ShutdownWhileHandlingPortChangeLeavesNoInterruptRequestInFlight) {
  std::atomic<int32_t> in_flight_when_added = -1;
  std::atomic<zx_status_t> shutdown_status = ZX_ERR_INTERNAL;
  Port4Tracker port4(this, [&] {
    in_flight_when_added = fake_device()->interrupt_requests_in_flight();
    shutdown_status = device()->Shutdown();
  });

  ConnectDevice(3, USB_SPEED_HIGH);
  Interrupt();
  port4.WaitRemoved();
  EXPECT_EQ(in_flight_when_added.load(), 0);
  EXPECT_OK(shutdown_status.load());
  EXPECT_EQ(fake_device()->interrupt_requests_in_flight(), 0);
}

// InterruptCallback() holds interrupt_queue_lock_ across RequestQueue(), so a
// concurrent Shutdown() cannot run CancelAll() until the request is queued.
TEST_F(SmaysHarness, ShutdownSerializesWithInFlightInterruptRequestQueue) {
  sync_completion_t entered_queue;
  sync_completion_t release_queue;
  sync_completion_t shutdown_started;
  sync_completion_t shutdown_done;
  std::atomic<bool> hooked = false;
  std::atomic<zx_status_t> shutdown_status = ZX_ERR_INTERNAL;
  zx::thread shutdown_handle;
  zx_status_t dup_status = ZX_ERR_INTERNAL;
  Port4Tracker port4(this);
  std::thread shutdown_thread;
  auto cleanup = fit::defer([&] {
    fake_device()->SetInterruptQueueHook(nullptr);
    sync_completion_signal(&release_queue);
    if (shutdown_thread.joinable()) {
      shutdown_thread.join();
    }
  });

  port4.ConnectAndWaitUntilParked();
  fake_device()->SetInterruptQueueHook(
      [&](usb_request_t* req, const usb_request_complete_callback_t* completion) {
        if (hooked.exchange(true)) {
          return false;
        }
        sync_completion_signal(&entered_queue);
        sync_completion_wait(&release_queue, ZX_TIME_INFINITE);
        return false;
      });

  fake_device()->SetInterruptActual(0);
  Interrupt();
  sync_completion_wait(&entered_queue, ZX_TIME_INFINITE);

  shutdown_thread = std::thread([&] {
    dup_status = zx::thread::self()->duplicate(ZX_RIGHT_INSPECT, &shutdown_handle);
    sync_completion_signal(&shutdown_started);
    if (dup_status != ZX_OK) {
      return;
    }
    shutdown_status = device()->Shutdown();
    sync_completion_signal(&shutdown_done);
  });
  sync_completion_wait(&shutdown_started, ZX_TIME_INFINITE);
  ASSERT_OK(dup_status);
  // Shutdown() must block on interrupt_queue_lock_ until RequestQueue()
  // finishes, so CancelAll() cannot race ahead of the request being queued.
  while (true) {
    ASSERT_FALSE(sync_completion_signaled(&shutdown_done));
    ASSERT_EQ(fake_device()->cancel_all_count(), 0u);
    zx_info_thread_t info = {};
    ASSERT_OK(shutdown_handle.get_info(ZX_INFO_THREAD, &info, sizeof(info), nullptr, nullptr));
    if (info.state == ZX_THREAD_STATE_BLOCKED_FUTEX) {
      break;
    }
    ASSERT_NE(info.state, ZX_THREAD_STATE_DEAD);
    zx::nanosleep(zx::deadline_after(zx::usec(100)));
  }
  EXPECT_EQ(fake_device()->cancel_all_count(), 0u);
  EXPECT_FALSE(sync_completion_signaled(&shutdown_done));

  sync_completion_signal(&release_queue);
  shutdown_thread.join();
  EXPECT_OK(shutdown_status.load());
  EXPECT_EQ(fake_device()->cancel_all_count(), 1u);
  port4.WaitRemoved();
  EXPECT_EQ(fake_device()->interrupt_requests_in_flight(), 0);
}

// Synchronous inline completion inside RequestQueue() acquires
// InterruptAttempt::lock while interrupt_queue_lock_ is held and pre-signals
// attempt->done without deadlocking.
TEST_F(SmaysHarness, InlineInterruptCompletionDoesNotDeadlock) {
  std::atomic<bool> completed_inline = false;
  Port4Tracker port4(this);
  auto clear_hook = fit::defer([&] { fake_device()->SetInterruptQueueHook(nullptr); });

  const uint32_t parked_before = port4.ConnectAndWaitUntilParked();
  fake_device()->SetInterruptQueueHook(
      [&](usb_request_t* req, const usb_request_complete_callback_t* completion) {
        if (completed_inline.exchange(true)) {
          return false;
        }
        usb_request_complete(req, ZX_OK, 0, completion);
        return true;
      });

  fake_device()->SetInterruptActual(0);
  Interrupt();
  fake_device()->WaitForInterruptParked(parked_before + 1);
  EXPECT_TRUE(completed_inline.load());
  EXPECT_OK(device()->Shutdown());
  port4.WaitRemoved();
}

// A failed CancelAll() leaves the interrupt request with the parent, so only
// Shutdown() can wake InterruptCallback(). UnbindDevice() releases the hub
// before Unplug() completes the request.
void ExpectShutdownWakesWhenCancelAllFails(SmaysHarness* harness, zx_status_t cancel_status,
                                           zx_status_t expected_shutdown_status) {
  Port4Tracker port4(harness);
  port4.ConnectAndWaitUntilParked();

  harness->fake_device()->SetCancelAllStatus(cancel_status);
  EXPECT_EQ(harness->device()->Shutdown(), expected_shutdown_status);
  port4.WaitRemoved();
  EXPECT_EQ(harness->fake_device()->interrupt_requests_in_flight(), 1);
}

TEST_F(SmaysHarness, ShutdownWakesInterruptThreadWhenCancelAllFails) {
  ExpectShutdownWakesWhenCancelAllFails(this, ZX_ERR_IO, ZX_ERR_IO);
}

TEST_F(SmaysHarness, ShutdownWakesInterruptThreadWhenCancelAllReturnsNotPresent) {
  ExpectShutdownWakesWhenCancelAllFails(this, ZX_ERR_IO_NOT_PRESENT, ZX_OK);
}

TEST_F(SmaysHarness, FailedInterruptRequestRemovesDevices) {
  Port4Tracker port4(this);
  port4.ConnectAndWaitUntilParked();

  // Completes the parked interrupt request with ZX_ERR_IO_REFUSED.
  fake_device()->Unplug();
  port4.WaitRemoved();
}

TEST_F(SmaysHarness, GetPortStatusErrorRemovesDevicesAndLeavesNoInterruptRequestInFlight) {
  Port4Tracker port4(this);
  port4.ConnectAndWaitUntilParked();
  const uint32_t get_port_status_before = fake_device()->get_port_status_count();

  fake_device()->SetGetPortStatusStatus(ZX_ERR_IO);
  ConnectDevice(0, USB_SPEED_HIGH);
  ConnectDevice(1, USB_SPEED_HIGH);
  Interrupt();
  port4.WaitRemoved();
  EXPECT_EQ(fake_device()->get_port_status_count(), get_port_status_before + 1);
  EXPECT_EQ(fake_device()->interrupt_requests_in_flight(), 0);
}

TEST_F(SmaysHarness, GetPortStatusErrorClearsPendingEnumerationList) {
  sync_completion_t port4_added;
  sync_completion_t port4_removed;
  std::atomic<uint32_t> port1_removed_count = 0;
  std::atomic<uint32_t> unexpected_port_calls = 0;
  SetConnectCallback([&](uint32_t port, usb_speed_t speed) {
    if (port == 4) {
      sync_completion_signal(speed == kDisconnectedSpeed ? &port4_removed : &port4_added);
      return ZX_OK;
    }
    if (port == 1) {
      if (speed == kDisconnectedSpeed) {
        port1_removed_count++;
      } else {
        // Port 2 is queued in pending_enumeration_list_; fail its post-reset
        // GetPortStatus() before InterruptCallback() finishes enumerating it.
        fake_device()->SetGetPortStatusStatus(ZX_ERR_IO);
      }
      return ZX_OK;
    }
    unexpected_port_calls++;
    return ZX_ERR_INVALID_ARGS;
  });
  auto stop_dispatching = StartDispatching();
  auto unbind = fit::defer([&] { UnbindDevice(); });

  // Enumerate port 4 so teardown (ports 1..4) reports port 4 removed last,
  // strictly after port 2 is removed from pending_enumeration_list_.
  const uint32_t parked_before = fake_device()->WaitForInterruptParked();
  ConnectDevice(3, USB_SPEED_HIGH);
  Interrupt();
  sync_completion_wait(&port4_added, ZX_TIME_INFINITE);
  fake_device()->WaitForInterruptParked(parked_before + 1);

  ConnectDevice(0, USB_SPEED_HIGH);
  ConnectDevice(1, USB_SPEED_HIGH);
  Interrupt();

  sync_completion_wait(&port4_removed, ZX_TIME_INFINITE);
  EXPECT_FALSE(device()->HasPendingEnumerationsForTesting());
  EXPECT_EQ(fake_device()->interrupt_requests_in_flight(), 0);
  UnbindDevice();
  EXPECT_EQ(port1_removed_count.load(), 1u);
  EXPECT_EQ(unexpected_port_calls.load(), 0u);
}

// Completes the interrupt request with `actual` bytes, which UsbHubDevice must
// reject, and expects port 4 to be reported removed.
void ExpectInvalidInterruptLengthRemovesDevice(SmaysHarness* harness, size_t actual) {
  Port4Tracker port4(harness);
  port4.ConnectAndWaitUntilParked();

  harness->fake_device()->SetInterruptActual(actual);
  harness->Interrupt();
  port4.WaitRemoved();
}

// kSmaysHubDescriptor with an 8-byte interrupt endpoint.
constexpr uint8_t kWideInterruptHubDescriptor[] = {
    9, 2, 25,   0, 1, 1, 0,  224, 50,  // Configuration descriptor (1 interface, 25 bytes)
    9, 4, 0,    0, 1, 9, 0,  0,   0,   // Interface 0 (b_num_endpoints = 1)
    7, 5, 0x81, 3, 8, 0, 12,           // Interrupt IN endpoint (w_max_packet_size = 8)
};

// A SMAYS hub whose interrupt request holds more bytes than UsbHubDevice
// accepts.
class WideInterruptHarness : public SmaysHarness {
 protected:
  void ConfigureFake() override {
    fake_device()->SetDescriptorOverride(
        cpp20::span(kWideInterruptHubDescriptor, sizeof(kWideInterruptHubDescriptor)));
  }
};

// Pre-existing data_length > hub_bit_count compares bytes against the bit count
// (b_nbr_ports + 1 = 5 for this 4-port hub, looser than USB 2.0 §11.12.4's
// ceil((N + 1) / 8) = 1 byte). This tests the current bound as implemented.
TEST_F(WideInterruptHarness, MaxLengthInterruptDataIsAccepted) {
  Port4Tracker port4(this);
  fake_device()->WaitForInterruptParked();

  fake_device()->SetInterruptActual(5);
  ConnectDevice(3, USB_SPEED_HIGH);
  Interrupt();
  port4.WaitAdded();
  EXPECT_OK(device()->Shutdown());
  port4.WaitRemoved();
}

// Six bytes fit in this harness's request, so only the hub_bit_count limit
// rejects them.
TEST_F(WideInterruptHarness, OversizedInterruptDataRemovesDevices) {
  ExpectInvalidInterruptLengthRemovesDevice(this, 6);
}

// This hub's interrupt request holds 1 byte, so 2 bytes cannot be copied.
TEST_F(SmaysHarness, UncopyableInterruptDataRemovesDevices) {
  ExpectInvalidInterruptLengthRemovesDevice(this, 2);
}

// A short interrupt transfer must not replay stale bits from the prior pass.
TEST_F(SmaysHarness, ShortInterruptDoesNotReplayStaleBitmap) {
  Port4Tracker port4(this);
  const uint32_t parked_before = port4.ConnectAndWaitUntilParked();
  const uint32_t before = fake_device()->get_port_status_count();

  fake_device()->SetInterruptActual(0);
  Interrupt();
  fake_device()->WaitForInterruptParked(parked_before + 1);
  EXPECT_EQ(fake_device()->get_port_status_count(), before);
  EXPECT_OK(device()->Shutdown());
  port4.WaitRemoved();
}

// A failed port reset removes the port from pending_enumeration_list_, so
// another port can enumerate and disconnecting the failed port later (live or
// during teardown) does not erase it from the list a second time.
TEST_F(SmaysHarness, DisconnectAfterFailedPortResetDoesNotDoubleErase) {
  Port4Tracker port4(this);
  uint32_t parked = fake_device()->WaitForInterruptParked();

  fake_device()->SetNextPortResetStatus(ZX_ERR_IO);
  ConnectDevice(0, USB_SPEED_HIGH);
  parked = InterruptAndWaitUntilParked(parked);
  EXPECT_EQ(fake_device()->port_reset_count(), 1u);
  EXPECT_EQ(port4.unexpected_port_calls(), 0u);

  // Port 4 can only enumerate if port 1 was removed from the pending list.
  parked = port4.ConnectAndWaitUntilParked();

  // Disconnecting port 1 must not double-erase from pending_enumeration_list_.
  DisconnectDevice(0);
  parked = InterruptAndWaitUntilParked(parked);
  EXPECT_EQ(port4.unexpected_port_calls(), 0u);

  DisconnectDevice(3);
  Interrupt();
  port4.WaitRemoved();
  parked = fake_device()->WaitForInterruptParked(parked + 1);

  // Fail a reset on port 2 with ZX_ERR_IO_NOT_PRESENT and leave it connected so
  // UnbindDevice() exercises hub teardown on a failed-reset port.
  fake_device()->SetNextPortResetStatus(ZX_ERR_IO_NOT_PRESENT);
  ConnectDevice(1, USB_SPEED_HIGH);
  InterruptAndWaitUntilParked(parked);
  EXPECT_EQ(fake_device()->port_reset_count(), 3u);
  UnbindDevice();
  EXPECT_EQ(port4.unexpected_port_calls(), 0u);
}

// Exercises queued port 2 failing ResetPort() with `reset_status` while port 4
// is already queued behind it. On transient failures, BeginEnumeration()
// advances to port 4; on ZX_ERR_IO_NOT_PRESENT (hub disconnected), it skips
// advancing and teardown cleans up the stranded queued port.
void RunQueuedPortResetFailure(SmaysHarness* harness, zx_status_t reset_status,
                               bool expect_port4_enumerates) {
  sync_completion_t port1_added;
  sync_completion_t port4_added;
  sync_completion_t port4_removed;
  std::atomic<bool> unexpected_port_call = false;
  harness->SetConnectCallback([&](uint32_t port, usb_speed_t speed) {
    switch (port) {
      case 1:
        if (speed != kDisconnectedSpeed) {
          harness->fake_device()->SetNextPortResetStatus(reset_status);
          sync_completion_signal(&port1_added);
        }
        return ZX_OK;
      case 4:
        if (speed == kDisconnectedSpeed) {
          sync_completion_signal(&port4_removed);
        } else {
          sync_completion_signal(&port4_added);
        }
        return ZX_OK;
      default:
        unexpected_port_call = true;
        return ZX_ERR_INVALID_ARGS;
    }
  });
  fit::deferred_callback dispatcher = harness->StartDispatching();
  auto unbind = fit::defer([&] { harness->UnbindDevice(); });

  uint32_t parked = harness->fake_device()->WaitForInterruptParked();
  harness->ConnectDevice(0, USB_SPEED_HIGH);
  harness->ConnectDevice(1, USB_SPEED_HIGH);
  harness->ConnectDevice(3, USB_SPEED_HIGH);
  harness->Interrupt();
  if (expect_port4_enumerates) {
    sync_completion_wait(&port4_added, ZX_TIME_INFINITE);
    EXPECT_TRUE(sync_completion_signaled(&port1_added));
    EXPECT_EQ(harness->fake_device()->port_reset_count(), 3u);

    parked = harness->fake_device()->WaitForInterruptParked(parked + 1);
    harness->DisconnectDevice(1);
    harness->InterruptAndWaitUntilParked(parked);

    harness->DisconnectDevice(0);
    harness->DisconnectDevice(3);
    harness->Interrupt();
    sync_completion_wait(&port4_removed, ZX_TIME_INFINITE);
  } else {
    sync_completion_wait(&port1_added, ZX_TIME_INFINITE);
    harness->fake_device()->WaitForInterruptParked(parked + 1);
    EXPECT_FALSE(sync_completion_signaled(&port4_added));
    EXPECT_EQ(harness->fake_device()->port_reset_count(), 2u);
  }
  harness->UnbindDevice();
  EXPECT_FALSE(unexpected_port_call.load());
}

TEST_F(SmaysHarness, FailedPortResetAdvancesQueuedEnumeration) {
  RunQueuedPortResetFailure(this, ZX_ERR_IO, /*expect_port4_enumerates=*/true);
}

TEST_F(SmaysHarness, HubDisconnectedPortResetSkipsQueuedEnumeration) {
  RunQueuedPortResetFailure(this, ZX_ERR_IO_NOT_PRESENT, /*expect_port4_enumerates=*/false);
}

// Disconnecting a port mid-reset while it is alone in pending_enumeration_list_
// erases it via InContainer() so the list becomes empty and subsequently
// connected ports can enumerate.
TEST_F(SmaysHarness, MidResetDisconnectErasesQueuedPort) {
  Port4Tracker port4(this);
  const uint32_t parked = fake_device()->WaitForInterruptParked();

  fake_device()->SetDisconnectOnNextPortReset(true);
  ConnectDevice(0, USB_SPEED_HIGH);
  InterruptAndWaitUntilParked(parked);
  EXPECT_EQ(fake_device()->port_reset_count(), 1u);
  EXPECT_EQ(port4.unexpected_port_calls(), 0u);

  port4.ConnectAndWaitUntilParked();

  DisconnectDevice(3);
  Interrupt();
  port4.WaitRemoved();
  UnbindDevice();
  EXPECT_EQ(port4.unexpected_port_calls(), 0u);
}

// Re-plugging an already-enabled port must wait for the new port reset to
// finish instead of invoking HandleResetComplete() from the stale pre-reset
// PORT_ENABLE bit in the connection-change snapshot.
TEST_F(SmaysHarness, ReplugWaitsForNewPortResetBeforeAddingDevice) {
  Port4Tracker port4(this);

  // Enumerate port 4 once so PORT_ENABLE is set and reset_pending is false.
  uint32_t parked = port4.ConnectAndWaitUntilParked();
  ASSERT_EQ(port4.added_count(), 1u);
  EXPECT_EQ(port4.removed_count(), 0u);
  EXPECT_EQ(fake_device()->port_reset_count(), 1u);
  EXPECT_TRUE(fake_device()->PortEnabled(3));

  // Re-plug port 4 while the new port reset stays in progress.
  fake_device()->SetNextPortResetMode(FakeDevice::PortResetMode::kStayResetting);
  ConnectDevice(3, USB_SPEED_HIGH);
  parked = InterruptAndWaitUntilParked(parked);
  EXPECT_EQ(port4.removed_count(), 1u);
  EXPECT_EQ(fake_device()->port_reset_count(), 2u);
  ASSERT_EQ(port4.added_count(), 1u);
  EXPECT_TRUE(device()->HasPendingEnumerationsForTesting());
  EXPECT_TRUE(ResetPending(3));
  EXPECT_FALSE(fake_device()->PortEnabled(3));

  // Complete the new reset; DeviceAdded() runs only after post-reset status.
  fake_device()->CompletePortReset(3);
  InterruptAndWaitUntilParked(parked);
  EXPECT_EQ(port4.added_count(), 2u);
  EXPECT_FALSE(device()->HasPendingEnumerationsForTesting());

  EXPECT_OK(device()->Shutdown());
  UnbindDevice();
  EXPECT_EQ(port4.added_count(), 2u);
  EXPECT_EQ(port4.removed_count(), 2u);
  EXPECT_EQ(port4.unexpected_port_calls(), 0u);
}

// Disconnecting the resetting head port advances pending_enumeration_list_ so
// a port already queued behind it still enumerates.
TEST_F(SmaysHarness, DisconnectResettingHeadPortAdvancesQueuedPort) {
  HubPortTracker ports(this, /*allowed_ports_mask=*/0b1001, [&](uint32_t port) {
    if (port == 1) {
      // Disconnect port 2 before HandleResetComplete(1) starts resetting it.
      // FakeDevice leaves an unconnected reset pending, so the next pass
      // disconnects port 2 while it is the head ahead of port 4.
      DisconnectDevice(1);
    }
  });

  const uint32_t parked = fake_device()->WaitForInterruptParked();
  ConnectDevice(0, USB_SPEED_HIGH);
  ConnectDevice(1, USB_SPEED_HIGH);
  ConnectDevice(3, USB_SPEED_HIGH);
  InterruptAndWaitUntilParked(parked);

  ASSERT_TRUE(ports.IsAdded(4));
  EXPECT_OK(device()->Shutdown());
  ports.WaitRemoved(1);
  ports.WaitRemoved(4);
  UnbindDevice();
  EXPECT_EQ(fake_device()->port_reset_count(), 3u);
  EXPECT_EQ(ports.unexpected_port_calls(), 0u);
}

// Re-plugging the resetting head while PORT_ENABLE is already set keeps it at
// the head so it enumerates first instead of resetting a queued port while the
// head is enabled at Default Address 0.
TEST_F(SmaysHarness, ReplugResettingHeadWithEnableSetKeepsHead) {
  std::atomic<bool> port2_added_before_port4 = false;
  std::atomic<bool> port4_seen = false;
  HubPortTracker ports(this, /*allowed_ports_mask=*/0b1011, [&](uint32_t port) {
    if (port == 1) {
      // Latch C_PORT_CONNECTION on port 2 before HandleResetComplete(1) calls
      // ResetPort(2) (which sets PORT_ENABLE on port 2).
      ConnectDevice(1, USB_SPEED_HIGH);
    } else if (port == 2) {
      port2_added_before_port4 = !port4_seen.load();
    } else if (port == 4) {
      port4_seen = true;
    }
  });

  const uint32_t parked = fake_device()->WaitForInterruptParked();
  ConnectDevice(0, USB_SPEED_HIGH);
  ConnectDevice(1, USB_SPEED_HIGH);
  ConnectDevice(3, USB_SPEED_HIGH);
  InterruptAndWaitUntilParked(parked);

  ASSERT_TRUE(ports.IsAdded(2));
  ASSERT_TRUE(ports.IsAdded(4));
  EXPECT_TRUE(port2_added_before_port4.load());
  EXPECT_OK(device()->Shutdown());
  ports.WaitRemoved(1);
  ports.WaitRemoved(2);
  ports.WaitRemoved(4);
  UnbindDevice();
  EXPECT_EQ(fake_device()->port_reset_count(), 3u);
  EXPECT_EQ(ports.unexpected_port_calls(), 0u);
}

// Re-plugging the resetting head while PORT_RESET is still active keeps it at
// the head until its reset finishes, rather than starting a concurrent reset on
// a queued port.
TEST_F(SmaysHarness, ReplugResettingHeadWithResetInProgressKeepsHead) {
  std::atomic<bool> port2_added_before_port4 = false;
  std::atomic<bool> port4_seen = false;
  HubPortTracker ports(this, /*allowed_ports_mask=*/0b1011, [&](uint32_t port) {
    if (port == 1) {
      // Hold port 2 in PORT_RESET and latch C_PORT_CONNECTION so the next pass
      // handles port 2 while PORT_RESET is still set.
      fake_device()->SetNextPortResetMode(FakeDevice::PortResetMode::kStayResetting);
      ConnectDevice(1, USB_SPEED_HIGH);
    } else if (port == 2) {
      port2_added_before_port4 = !port4_seen.load();
    } else if (port == 4) {
      port4_seen = true;
    }
  });

  uint32_t parked = fake_device()->WaitForInterruptParked();
  ConnectDevice(0, USB_SPEED_HIGH);
  ConnectDevice(1, USB_SPEED_HIGH);
  ConnectDevice(3, USB_SPEED_HIGH);
  parked = InterruptAndWaitUntilParked(parked);
  ASSERT_TRUE(ports.IsAdded(1));
  EXPECT_FALSE(ports.IsAdded(2));
  EXPECT_FALSE(ports.IsAdded(4));
  EXPECT_EQ(fake_device()->port_reset_count(), 2u);
  EXPECT_TRUE(ResetPending(1));

  // Complete port 2's reset; port 2 must finish before port 4 is enumerated.
  fake_device()->CompletePortReset(1);
  InterruptAndWaitUntilParked(parked);
  ASSERT_TRUE(ports.IsAdded(2));
  ASSERT_TRUE(ports.IsAdded(4));
  EXPECT_TRUE(port2_added_before_port4.load());
  EXPECT_OK(device()->Shutdown());
  ports.WaitRemoved(1);
  ports.WaitRemoved(2);
  ports.WaitRemoved(4);
  UnbindDevice();
  EXPECT_EQ(fake_device()->port_reset_count(), 3u);
  EXPECT_EQ(ports.unexpected_port_calls(), 0u);
}

// Re-plugging the resetting head after a mid-reset bounce leaves it Disabled
// (both PORT_ENABLE and PORT_RESET clear) advances the queued port and
// re-queues the bounced port behind it.
TEST_F(SmaysHarness, ReplugResettingHeadAbortedToDisabledAdvancesQueuedPort) {
  std::atomic<bool> port4_added_before_port2 = false;
  std::atomic<bool> port4_seen = false;
  HubPortTracker ports(this, /*allowed_ports_mask=*/0b1011, [&](uint32_t port) {
    if (port == 1) {
      // Simulate port 2 bouncing mid-reset into Disabled with
      // C_PORT_CONNECTION | PORT_CONNECTION set.
      fake_device()->SetNextPortResetMode(FakeDevice::PortResetMode::kAbortToDisabled);
    } else if (port == 2) {
      port4_added_before_port2 = port4_seen.load();
    } else if (port == 4) {
      port4_seen = true;
    }
  });

  const uint32_t parked = fake_device()->WaitForInterruptParked();
  ConnectDevice(0, USB_SPEED_HIGH);
  ConnectDevice(1, USB_SPEED_HIGH);
  ConnectDevice(3, USB_SPEED_HIGH);
  InterruptAndWaitUntilParked(parked);

  ASSERT_TRUE(ports.IsAdded(4));
  ASSERT_TRUE(ports.IsAdded(2));
  EXPECT_TRUE(port4_added_before_port2.load());
  EXPECT_OK(device()->Shutdown());
  ports.WaitRemoved(1);
  ports.WaitRemoved(2);
  ports.WaitRemoved(4);
  UnbindDevice();
  EXPECT_EQ(fake_device()->port_reset_count(), 4u);
  EXPECT_EQ(ports.unexpected_port_calls(), 0u);
}

// Disconnecting a queued non-head port removes it without resetting the
// currently resetting head port a second time.
TEST_F(SmaysHarness, DisconnectQueuedNonHeadPortDoesNotResetHeadAgain) {
  HubPortTracker ports(this, /*allowed_ports_mask=*/0b1101, [&](uint32_t port) {
    if (port == 1) {
      // Queue port 2 behind port 4 on the pass where port 3 completes reset.
      ConnectDevice(1, USB_SPEED_HIGH);
    } else if (port == 3) {
      // Disconnect port 2 so the next pass processes port 2's disconnect (lower
      // port number) before port 4's reset completion while port 4 is the head.
      DisconnectDevice(1);
    }
  });

  fake_device()->WaitForInterruptParked();
  ConnectDevice(0, USB_SPEED_HIGH);
  ConnectDevice(2, USB_SPEED_HIGH);
  ConnectDevice(3, USB_SPEED_HIGH);
  Interrupt();

  ports.WaitAdded(4);
  EXPECT_OK(device()->Shutdown());
  ports.WaitRemoved(1);
  ports.WaitRemoved(3);
  ports.WaitRemoved(4);
  UnbindDevice();
  EXPECT_EQ(fake_device()->port_reset_count(), 3u);
  EXPECT_EQ(ports.unexpected_port_calls(), 0u);
}

// Hub teardown erases pending_enumeration_list_ entries without starting port
// resets for ports queued behind the head.
TEST_F(SmaysHarness, HubTeardownDoesNotStartNewPortReset) {
  std::atomic<zx_status_t> shutdown_status = ZX_ERR_INTERNAL;
  HubPortTracker ports(this, /*allowed_ports_mask=*/0b0001, [&](uint32_t port) {
    if (port == 1) {
      // Shut down while ports 2 and 4 are queued; HandleResetComplete(1) starts
      // ResetPort(2) and then DisconnectAllPorts() tears down [port 2, port 4].
      shutdown_status = device()->Shutdown();
    }
  });

  fake_device()->WaitForInterruptParked();
  ConnectDevice(0, USB_SPEED_HIGH);
  ConnectDevice(1, USB_SPEED_HIGH);
  ConnectDevice(3, USB_SPEED_HIGH);
  Interrupt();

  ports.WaitRemoved(1);
  // Stop the driver dispatcher so teardown of ports 2 and 4 has completed
  // before checking port_reset_count().
  UnbindDevice();
  EXPECT_OK(shutdown_status.load());
  EXPECT_EQ(fake_device()->port_reset_count(), 2u);
  EXPECT_EQ(ports.unexpected_port_calls(), 0u);
}

// Disconnecting an already-enumerated port (not in pending_enumeration_list_)
// while another port is resetting must not reset the head port again.
TEST_F(SmaysHarness, DisconnectEnumeratedPortWhileOtherPortResetsDoesNotResetAgain) {
  HubPortTracker ports(this, /*allowed_ports_mask=*/0b1101, [&](uint32_t port) {
    if (port == 3) {
      // Disconnect already-enumerated port 1 so the next pass processes port
      // 1's disconnect before port 4's reset completion while port 4 is head.
      DisconnectDevice(0);
    }
  });

  // Enumerate port 1 first so it is not in pending_enumeration_list_.
  ports.ConnectAndWaitUntilParked(1);

  ConnectDevice(2, USB_SPEED_HIGH);
  ConnectDevice(3, USB_SPEED_HIGH);
  Interrupt();

  ports.WaitRemoved(1);
  ports.WaitAdded(4);
  EXPECT_OK(device()->Shutdown());
  ports.WaitRemoved(3);
  ports.WaitRemoved(4);
  UnbindDevice();
  EXPECT_EQ(fake_device()->port_reset_count(), 3u);
  EXPECT_EQ(ports.unexpected_port_calls(), 0u);
}

// Fatal GetPortStatus() error teardown (where shutting_down_ is false) also
// skips EnumerateNext() when erasing queued ports.
TEST_F(SmaysHarness, GetPortStatusErrorTeardownDoesNotStartNewPortReset) {
  HubPortTracker ports(this, /*allowed_ports_mask=*/0b1001, [&](uint32_t port) {
    if (port == 1) {
      // Fail port 2's post-reset GetPortStatus() while [port 2, port 3] are in
      // pending_enumeration_list_ and shutting_down_ is still false.
      fake_device()->SetGetPortStatusStatus(ZX_ERR_IO);
    }
  });

  // Enumerate port 4 first so port 4's DeviceRemoved() runs after ports 2 and 3
  // have been torn down while shutting_down_ is still false.
  ports.ConnectAndWaitUntilParked(4);

  ConnectDevice(0, USB_SPEED_HIGH);
  ConnectDevice(1, USB_SPEED_HIGH);
  ConnectDevice(2, USB_SPEED_HIGH);
  Interrupt();

  ports.WaitRemoved(4);
  EXPECT_FALSE(device()->HasPendingEnumerationsForTesting());
  EXPECT_EQ(fake_device()->port_reset_count(), 3u);
  UnbindDevice();
  EXPECT_EQ(ports.removed_count(1), 1u);
  EXPECT_EQ(ports.unexpected_port_calls(), 0u);
}

}  // namespace
