// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.peripheral/cpp/wire.h>
#include <fidl/fuchsia.hardware.usb.virtual.bus/cpp/wire.h>
#include <fidl/fuchsia.hardware.usb.virtualbustest/cpp/fidl.h>
#include <lib/component/incoming/cpp/directory.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/component/incoming/cpp/service_member_watcher.h>
#include <lib/ddk/platform-defs.h>
#include <lib/driver/testing/cpp/driver_runtime.h>
#include <lib/fit/defer.h>
#include <lib/usb-virtual-bus-launcher/usb-virtual-bus-launcher.h>
#include <lib/zx/channel.h>
#include <lib/zx/time.h>
#include <zircon/status.h>
#include <zircon/types.h>

#include <array>
#include <cstddef>
#include <cstdint>
#include <optional>
#include <random>
#include <utility>
#include <vector>

#include <fbl/string.h>
#include <gtest/gtest.h>
#include <usb/usb.h>

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace usb_virtual_bus {
namespace {

namespace virtualbustest = fuchsia_hardware_usb_virtualbustest;

constexpr const char kManufacturer[] = "Google";
constexpr const char kProduct[] = "USB Virtual Bus Virtual Device";
constexpr const char kSerial[] = "ebfd5ad49d2a";

class VirtualBusTest : public testing::Test {
 public:
  void SetUp() override {
    auto bus = usb_virtual::BusLauncher::Create({
        fuchsia_component_test::Capability::WithService(fuchsia_component_test::Service{
            {.name = fuchsia_hardware_usb_virtualbustest::BusTestService::Name}}),
        fuchsia_component_test::Capability::WithService(fuchsia_component_test::Service{
            {.name = fuchsia_hardware_usb_virtualbustest::ExpectBusTestService::Name}}),
    });
    ASSERT_EQ(bus.status_value(), ZX_OK);
    bus_ = std::move(bus.value());
    InitUsbVirtualBus();

    bus_test_.Bind(Connect<virtualbustest::BusTestService::Device>());
    async_bus_test_.Bind(Connect<virtualbustest::BusTestService::Device>(),
                         fdf::Dispatcher::GetCurrent()->async_dispatcher());
    expect_bus_test_.Bind(Connect<virtualbustest::ExpectBusTestService::Device>(),
                          fdf::Dispatcher::GetCurrent()->async_dispatcher());
  }

  void TearDown() override {
    ASSERT_EQ(bus_->ClearPeripheralDeviceFunctions(), ZX_OK);
    ASSERT_EQ(bus_->Disable(), ZX_OK);
  }

  template <typename ServiceMember>
  fidl::ClientEnd<typename ServiceMember::ProtocolType> Connect() {
    component::SyncServiceMemberWatcher<ServiceMember> watcher(bus_->GetExposedDir());
    zx::result result = watcher.GetNextInstance(false);
    if (result.is_error()) {
      ADD_FAILURE() << "Failed to find service instance: " << result.status_string();
      return {};
    }
    return std::move(result.value());
  }

 protected:
  void InitUsbVirtualBus();
  void VerifyControlRequestQueueTransfer(bool is_in, bool direct, size_t size, uint8_t base_byte);
  void VerifyBulkOutTransfer(uint8_t base_byte = 0);
  fdf_testing::DriverRuntime& runtime() { return runtime_; }

  fdf_testing::DriverRuntime runtime_;
  fidl::SyncClient<virtualbustest::BusTest> bus_test_;
  fidl::Client<virtualbustest::BusTest> async_bus_test_;
  fidl::Client<virtualbustest::ExpectBusTest> expect_bus_test_;
  std::optional<usb_virtual::BusLauncher> bus_;
};

void VirtualBusTest::InitUsbVirtualBus() {
  namespace usb_peripheral = fuchsia_hardware_usb_peripheral;
  using ConfigurationDescriptor =
      ::fidl::VectorView<fuchsia_hardware_usb_peripheral::wire::FunctionDescriptor>;

  usb_peripheral::wire::DeviceDescriptor device_desc = {};
  device_desc.bcd_usb = 0x0200;
  device_desc.b_device_class = 0;
  device_desc.b_device_sub_class = 0;
  device_desc.b_device_protocol = 0;
  device_desc.b_max_packet_size0 = 64;
  device_desc.bcd_device = 0x0100;
  device_desc.b_num_configurations = 1;

  device_desc.manufacturer = fidl::StringView(kManufacturer);
  device_desc.product = fidl::StringView(kProduct);
  device_desc.serial = fidl::StringView(kSerial);

  device_desc.id_vendor = 0x18D1;
  device_desc.id_product = 2;

  usb_peripheral::wire::FunctionDescriptor usb_cdc_ecm_function_desc = {
      .interface_class = fidl::ToUnderlying(fdescriptor::UsbClass::kVendor),
      .interface_subclass = 0,
      .interface_protocol = 0,
  };

  std::vector<usb_peripheral::wire::FunctionDescriptor> function_descs;
  function_descs.push_back(usb_cdc_ecm_function_desc);
  std::vector<ConfigurationDescriptor> config_descs;
  config_descs.emplace_back(
      fidl::VectorView<usb_peripheral::wire::FunctionDescriptor>::FromExternal(function_descs));

  ASSERT_EQ(bus_->SetupPeripheralDevice(std::move(device_desc), std::move(config_descs)), ZX_OK);
}

TEST_F(VirtualBusTest, ControlOutTransfer) {
  static const size_t kExpectedDataSize = 19;

  bool expect_completed = false;
  expect_bus_test_->ExpectControl({false, {}}).Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    if (result.is_ok()) {
      for (size_t i = 0; i < kExpectedDataSize; i++) {
        EXPECT_EQ(result->out_data()[i], static_cast<uint8_t>(i));
      }
    }
    expect_completed = true;
  });

  bool sync_completed = false;
  expect_bus_test_->Sync().Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    sync_completed = true;
  });
  runtime().RunUntil([&]() { return sync_completed; });

  std::vector<uint8_t> data(kExpectedDataSize);
  for (size_t i = 0; i < data.size(); i++) {
    data[i] = static_cast<uint8_t>(i);
  }
  auto result = bus_test_->Control({false, std::move(data)});
  ASSERT_TRUE(result.is_ok());

  runtime().RunUntil([&]() { return expect_completed; });
  runtime().RunUntilIdle();
}

TEST_F(VirtualBusTest, ControlInTransfer) {
  static const size_t kExpectedDataSize = 3;

  std::vector<uint8_t> data(kExpectedDataSize);
  for (size_t i = 0; i < data.size(); i++) {
    data[i] = static_cast<uint8_t>(i);
  }
  bool expect_completed = false;
  expect_bus_test_->ExpectControl({true, std::move(data)}).Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    expect_completed = true;
  });

  bool sync_completed = false;
  expect_bus_test_->Sync().Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    sync_completed = true;
  });
  runtime().RunUntil([&]() { return sync_completed; });

  auto result = bus_test_->Control({true, {}});
  ASSERT_TRUE(result.is_ok());
  EXPECT_EQ(result->in_data().size(), kExpectedDataSize);
  for (size_t i = 0; i < kExpectedDataSize; i++) {
    EXPECT_EQ(result->in_data()[i], static_cast<uint8_t>(i));
  }

  runtime().RunUntil([&]() { return expect_completed; });
  runtime().RunUntilIdle();
}

void VirtualBusTest::VerifyControlRequestQueueTransfer(bool is_in, bool direct, size_t size,
                                                       uint8_t base_byte) {
  std::vector<uint8_t> expected_data(size);
  for (size_t i = 0; i < expected_data.size(); i++) {
    expected_data[i] = static_cast<uint8_t>(base_byte + i);
  }

  bool expect_completed = false;
  auto cancel_expect = fit::defer([this] { expect_bus_test_ = {}; });
  expect_bus_test_->ExpectControl({is_in, is_in ? expected_data : std::vector<uint8_t>{}})
      .Then([&](auto& result) {
        auto done = fit::defer([&] { expect_completed = true; });
        EXPECT_TRUE(result.is_ok());
        if (!is_in && result.is_ok()) {
          ASSERT_EQ(result->out_data().size(), expected_data.size());
          EXPECT_EQ(result->out_data(), expected_data);
        }
      });

  bool sync_completed = false;
  expect_bus_test_->Sync().Then([&](auto& result) {
    auto done = fit::defer([&] { sync_completed = true; });
    EXPECT_TRUE(result.is_ok());
  });
  runtime().RunUntil([&] { return sync_completed; });

  auto result = bus_test_->ControlRequestQueue(
      {is_in, direct, is_in ? std::vector<uint8_t>{} : expected_data});
  ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
  if (is_in) {
    ASSERT_EQ(result->in_data().size(), expected_data.size());
    EXPECT_EQ(result->in_data(), expected_data);
  }

  runtime().RunUntil([&] { return expect_completed; });
  cancel_expect.cancel();
  runtime().RunUntilIdle();
}

TEST_F(VirtualBusTest, ControlRequestQueueOutTransfer) {
  VerifyControlRequestQueueTransfer(/*is_in=*/false, /*direct=*/false, /*size=*/19,
                                    /*base_byte=*/0x00);
}

TEST_F(VirtualBusTest, ControlRequestQueueInTransfer) {
  VerifyControlRequestQueueTransfer(/*is_in=*/true, /*direct=*/false, /*size=*/11,
                                    /*base_byte=*/0x20);
}

TEST_F(VirtualBusTest, DirectControlRequestQueueOutTransfer) {
  VerifyControlRequestQueueTransfer(/*is_in=*/false, /*direct=*/true, /*size=*/13,
                                    /*base_byte=*/0x40);
}

TEST_F(VirtualBusTest, DirectControlRequestQueueInTransfer) {
  VerifyControlRequestQueueTransfer(/*is_in=*/true, /*direct=*/true, /*size=*/7,
                                    /*base_byte=*/0x60);
}

void VirtualBusTest::VerifyBulkOutTransfer(uint8_t base_byte) {
  static constexpr size_t kExpectedDataSize = 8;

  bool expect_completed = false;
  auto cleanup = fit::defer([this]() { expect_bus_test_ = {}; });
  expect_bus_test_->ExpectOut().Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    if (result.is_ok()) {
      EXPECT_EQ(result->data().size(), kExpectedDataSize);
      for (size_t i = 0; i < result->data().size(); i++) {
        EXPECT_EQ(result->data()[i], static_cast<uint8_t>(base_byte + i));
      }
    }
    expect_completed = true;
  });

  bool sync_completed = false;
  expect_bus_test_->Sync().Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    sync_completed = true;
  });
  runtime().RunUntil([&]() { return sync_completed; });

  std::vector<uint8_t> data(kExpectedDataSize);
  for (size_t i = 0; i < data.size(); i++) {
    data[i] = static_cast<uint8_t>(base_byte + i);
  }
  auto result = bus_test_->Out(std::move(data));
  ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
  EXPECT_EQ(result->actual(), kExpectedDataSize);

  runtime().RunUntil([&]() { return expect_completed; });
  runtime().RunUntilIdle();
  cleanup.cancel();
}

TEST_F(VirtualBusTest, OutTransfer) { ASSERT_NO_FATAL_FAILURE(VerifyBulkOutTransfer()); }

TEST_F(VirtualBusTest, InTransfer) {
  static const size_t kExpectedDataSize = 5;

  std::vector<uint8_t> data(kExpectedDataSize);
  for (size_t i = 0; i < data.size(); i++) {
    data[i] = static_cast<uint8_t>(i);
  }
  bool expect_completed = false;
  expect_bus_test_->ExpectIn(std::move(data)).Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    if (result.is_ok()) {
      EXPECT_EQ(result->actual(), kExpectedDataSize);
    }
    expect_completed = true;
  });

  bool sync_completed = false;
  expect_bus_test_->Sync().Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    sync_completed = true;
  });
  runtime().RunUntil([&]() { return sync_completed; });

  auto result = bus_test_->In(kExpectedDataSize);
  ASSERT_TRUE(result.is_ok());
  EXPECT_EQ(result->data().size(), kExpectedDataSize);
  for (size_t i = 0; i < kExpectedDataSize; i++) {
    EXPECT_EQ(result->data()[i], static_cast<uint8_t>(i));
  }

  runtime().RunUntil([&]() { return expect_completed; });
  runtime().RunUntilIdle();
}

TEST_F(VirtualBusTest, Reconnect) {
  bool disconnected = false;
  expect_bus_test_->Connect(false).Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    disconnected = true;
  });
  runtime().RunUntil([&]() { return disconnected; });

  bool connected = false;
  expect_bus_test_->Connect(true).Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    connected = true;
  });
  runtime().RunUntil([&]() { return connected; });
}

TEST_F(VirtualBusTest, RepeatedConfiguration) {
  for (int i = 0; i < 10; ++i) {
    ASSERT_EQ(bus_->ClearPeripheralDeviceFunctions(), ZX_OK);
    ASSERT_EQ(bus_->Disconnect(), ZX_OK);

    ASSERT_NO_FATAL_FAILURE(InitUsbVirtualBus());
    ASSERT_EQ(bus_->Enable(), ZX_OK);

    bus_test_ = {};
    async_bus_test_ = {};
    expect_bus_test_ = {};

    bus_test_ = fidl::SyncClient<virtualbustest::BusTest>(
        Connect<virtualbustest::BusTestService::Device>());
    async_bus_test_.Bind(Connect<virtualbustest::BusTestService::Device>(),
                         fdf::Dispatcher::GetCurrent()->async_dispatcher());
    expect_bus_test_.Bind(Connect<virtualbustest::ExpectBusTestService::Device>(),
                          fdf::Dispatcher::GetCurrent()->async_dispatcher());

    // Verify transfers still work after re-configuration
    static const size_t kExpectedDataSize = 8;
    bool expect_completed = false;
    expect_bus_test_->ExpectOut().Then([&](auto& result) {
      EXPECT_TRUE(result.is_ok());
      if (result.is_ok()) {
        EXPECT_EQ(result->data().size(), kExpectedDataSize);
      }
      expect_completed = true;
    });

    bool sync_completed = false;
    expect_bus_test_->Sync().Then([&](auto& result) {
      EXPECT_TRUE(result.is_ok());
      sync_completed = true;
    });
    runtime().RunUntil([&]() { return sync_completed; });

    std::vector<uint8_t> data(kExpectedDataSize);
    for (size_t i = 0; i < data.size(); i++) {
      data[i] = static_cast<uint8_t>(i);
    }
    auto result = bus_test_->Out(std::move(data));
    ASSERT_TRUE(result.is_ok());
    EXPECT_EQ(result->actual(), kExpectedDataSize);

    runtime().RunUntil([&]() { return expect_completed; });
    runtime().RunUntilIdle();
  }
}

TEST_F(VirtualBusTest, PendingRequestsDuringClearFunctions) {
  // Queue a request without setting expectation, so it remains pending.
  std::vector<uint8_t> data(8, 0xAA);
  bool request_completed = false;
  async_bus_test_->Out({data}).Then([&](auto& result) {
    // We expect this to fail or be cancelled because we are clearing functions.
    EXPECT_FALSE(result.is_ok());
    request_completed = true;
  });

  // Ensure the request is truly pending (not completed immediately).
  runtime().RunUntilIdle();
  ASSERT_FALSE(request_completed);

  // Trigger ClearFunctions using the launcher API. PerformBlockingWork runs the dispatcher
  // while waiting for the synchronous command to finish in the background.
  bool clear_completed = false;
  runtime().PerformBlockingWork([&]() {
    ASSERT_EQ(bus_->ClearPeripheralDeviceFunctions(), ZX_OK);
    clear_completed = true;
  });

  EXPECT_TRUE(request_completed);
  EXPECT_TRUE(clear_completed);
}

TEST_F(VirtualBusTest, RandomConnectDisconnect) {
  constexpr size_t kNumSteps = 32;
  constexpr int kDefaultSeed = 1;

  const int seed = GTEST_FLAG_GET(random_seed) != 0
                       ? testing::UnitTest::GetInstance()->random_seed()
                       : kDefaultSeed;
  SCOPED_TRACE(testing::Message() << "seed=" << seed
                                  << " (reproduce with --gtest_random_seed=" << seed << ")");
  std::mt19937 rng(static_cast<std::mt19937::result_type>(seed));

  zx::result dev_dir = component::OpenDirectoryAt(bus_->GetExposedDir(), "dev-topological");
  ASSERT_EQ(dev_dir.status_value(), ZX_OK);
  zx::result bus_end = component::ConnectAt<fuchsia_hardware_usb_virtual_bus::Bus>(
      dev_dir->borrow(), "usb-virtual-bus");
  ASSERT_EQ(bus_end.status_value(), ZX_OK);

  // Release fixture BusTest clients so |current_device| is the sole test handle watched for
  // closure.
  async_bus_test_ = {};
  fidl::ClientEnd<virtualbustest::BusTest> current_device = bus_test_.TakeClientEnd();
  ASSERT_TRUE(current_device.is_valid());

  size_t in_flight = 0;
  bool bus_connected = true;
  bool had_disconnect = false;
  fidl::WireClient<fuchsia_hardware_usb_virtual_bus::Bus> bus_client(
      std::move(*bus_end), fdf::Dispatcher::GetCurrent()->async_dispatcher());

  auto issue_op = [&](bool connect) {
    const bool overlapped = in_flight > 0;
    ++in_flight;
    auto on_reply = [&, connect, overlapped](auto& res) {
      --in_flight;
      ASSERT_TRUE(res.ok()) << (connect ? "Connect" : "Disconnect")
                            << " transport error: " << res.FormatDescription();
      const zx_status_t status = res->status;
      EXPECT_TRUE(status == ZX_OK || (overlapped && status == ZX_ERR_BAD_STATE))
          << (connect ? "Connect" : "Disconnect") << " failed: " << zx_status_get_string(status);
      if (status == ZX_OK) {
        bus_connected = connect;
        if (!connect) {
          had_disconnect = true;
        }
      }
    };
    if (connect) {
      bus_client->Connect().Then(std::move(on_reply));
    } else {
      bus_client->Disconnect().Then(std::move(on_reply));
    }
  };

  auto close_current_device = [&]() {
    if (current_device.is_valid()) {
      zx_signals_t observed = 0;
      ASSERT_EQ(current_device.channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(),
                                                  &observed),
                ZX_OK);
      ASSERT_TRUE(observed & ZX_CHANNEL_PEER_CLOSED);
      current_device.reset();
    }
  };

  auto settle = [&]() {
    runtime().RunUntil([&]() { return in_flight == 0; });
    if (HasFailure()) {
      return;
    }
    if (had_disconnect) {
      had_disconnect = false;
      ASSERT_NO_FATAL_FAILURE(close_current_device());
    }
  };

  // Deterministically exercise all four overlap pairs, starting from the opposite state so the
  // first operation runs asynchronously instead of returning early.
  for (const auto& [first, second] : std::array<std::pair<bool, bool>, 4>{
           {{false, false}, {true, true}, {false, true}, {true, false}}}) {
    if (bus_connected == first) {
      issue_op(!first);
      ASSERT_NO_FATAL_FAILURE(settle());
      ASSERT_FALSE(HasFailure());
    }
    issue_op(first);
    issue_op(second);
    ASSERT_NO_FATAL_FAILURE(settle());
    ASSERT_FALSE(HasFailure());
  }

  std::uniform_int_distribution<int> op_dist(0, 1);
  // 0: pipeline next call; 1: wait for bus reply; 2: wait for bus reply and verify device handle.
  std::uniform_int_distribution<int> wait_dist(0, 2);

  for (size_t step = 0; step < kNumSteps; ++step) {
    issue_op(op_dist(rng) == 0);

    const int wait_mode = wait_dist(rng);
    if (wait_mode == 0) {
      continue;
    }

    ASSERT_NO_FATAL_FAILURE(settle());
    ASSERT_FALSE(HasFailure()) << "Failure at step " << step;

    if (wait_mode == 2) {
      if (bus_connected) {
        if (!current_device.is_valid()) {
          current_device = Connect<virtualbustest::BusTestService::Device>();
          ASSERT_TRUE(current_device.is_valid()) << "Step " << step;
        } else {
          zx_signals_t observed = 0;
          EXPECT_EQ(current_device.channel().wait_one(ZX_CHANNEL_PEER_CLOSED,
                                                      zx::time::infinite_past(), &observed),
                    ZX_ERR_TIMED_OUT)
              << "Step " << step;
        }
      } else {
        ASSERT_FALSE(current_device.is_valid()) << "Step " << step;
      }
    }
  }

  ASSERT_NO_FATAL_FAILURE(settle());
  ASSERT_FALSE(HasFailure());

  // Verify the bus still completes a clean bulk OUT transfer after arbitrary transitions.
  issue_op(true);
  ASSERT_NO_FATAL_FAILURE(settle());
  ASSERT_FALSE(HasFailure());
  ASSERT_TRUE(bus_connected);

  if (!current_device.is_valid()) {
    current_device = Connect<virtualbustest::BusTestService::Device>();
    ASSERT_TRUE(current_device.is_valid());
  }
  bus_test_ = fidl::SyncClient<virtualbustest::BusTest>(std::move(current_device));
  ASSERT_NO_FATAL_FAILURE(VerifyBulkOutTransfer());

  // Verify a final disconnect tears down the host-side device channel cleanly.
  current_device = bus_test_.TakeClientEnd();
  issue_op(false);
  ASSERT_NO_FATAL_FAILURE(settle());
  ASSERT_FALSE(HasFailure());
  ASSERT_FALSE(bus_connected);
  ASSERT_FALSE(current_device.is_valid());
}

TEST_F(VirtualBusTest, DisconnectAndRebindEndpointWhileConfigured) {
  // 1. Verify a bulk OUT transfer succeeds through UsbFunction + usb-peripheral + usb-virtual-bus.
  ASSERT_NO_FATAL_FAILURE(VerifyBulkOutTransfer(0x10));

  // 2. Verify ConnectToEndpoint while already bound fails with ZX_ERR_ALREADY_BOUND.
  {
    bool connect_done = false;
    expect_bus_test_->ConnectEndpoint({false}).Then([&](auto& result) {
      auto done = fit::defer([&] { connect_done = true; });
      ASSERT_TRUE(result.is_error());
      ASSERT_TRUE(result.error_value().is_domain_error())
          << result.error_value().FormatDescription();
      EXPECT_EQ(result.error_value().domain_error(), ZX_ERR_ALREADY_BOUND);
    });
    runtime().RunUntil([&] { return connect_done; });
  }

  // 3. Queue a pending bulk OUT request on the active endpoint.
  bool pending_out_completed = false;
  zx_status_t pending_out_error = ZX_OK;
  expect_bus_test_->ExpectOut().Then([&](auto& result) {
    auto done = fit::defer([&] { pending_out_completed = true; });
    ASSERT_TRUE(result.is_error());
    ASSERT_TRUE(result.error_value().is_domain_error()) << result.error_value().FormatDescription();
    pending_out_error = result.error_value().domain_error();
  });

  bool sync_completed = false;
  expect_bus_test_->Sync().Then([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    sync_completed = true;
  });
  runtime().RunUntil([&] { return sync_completed; });
  ASSERT_FALSE(pending_out_completed);

  // 4. Call UsbFunction.DisconnectEndpoint while configured: the old Endpoint channel closes with
  // ZX_ERR_CANCELED without sending final completion events, canceling the pending OUT request.
  bool disconnect_completed = false;
  zx_status_t old_channel_epitaph = ZX_OK;
  expect_bus_test_->DisconnectEndpoint({false}).Then([&](auto& result) {
    auto done = fit::defer([&] { disconnect_completed = true; });
    ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
    old_channel_epitaph = result->old_channel_epitaph();
  });
  runtime().RunUntil([&] { return disconnect_completed && pending_out_completed; });
  EXPECT_EQ(old_channel_epitaph, ZX_ERR_CANCELED);
  EXPECT_EQ(pending_out_error, ZX_ERR_CANCELED);

  // 5. DisconnectEndpoint when already unbound is idempotent.
  {
    bool second_disconnect_completed = false;
    expect_bus_test_->DisconnectEndpoint({false}).Then([&](auto& result) {
      auto done = fit::defer([&] { second_disconnect_completed = true; });
      ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
      EXPECT_EQ(result->old_channel_epitaph(), ZX_OK);
    });
    runtime().RunUntil([&] { return second_disconnect_completed; });
  }

  // 6. Rebind via UsbFunction.ConnectToEndpoint while still configured.
  {
    bool rebind_completed = false;
    expect_bus_test_->ConnectEndpoint({false}).Then([&](auto& result) {
      auto done = fit::defer([&] { rebind_completed = true; });
      ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
    });
    runtime().RunUntil([&] { return rebind_completed; });
  }

  // 7. Verify bulk OUT transfers succeed again afterward on the rebound endpoint.
  ASSERT_NO_FATAL_FAILURE(VerifyBulkOutTransfer(0xA0));
}

}  // namespace
}  // namespace usb_virtual_bus
