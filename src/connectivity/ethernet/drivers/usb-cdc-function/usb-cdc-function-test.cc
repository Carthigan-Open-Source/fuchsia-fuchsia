// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "usb-cdc-function.h"

#include <endian.h>
#include <fidl/fuchsia.boot.metadata/cpp/fidl.h>
#include <fidl/fuchsia.hardware.network.driver/cpp/driver/fidl.h>
#include <fidl/fuchsia.hardware.network.driver/cpp/driver/wire_test_base.h>
#include <fidl/fuchsia.hardware.network.driver/cpp/fidl.h>
#include <fidl/fuchsia.hardware.network/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.function/cpp/fidl.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async/cpp/task.h>
#include <lib/async/default.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>
#include <lib/driver/compat/cpp/device_server.h>
#include <lib/driver/metadata/cpp/metadata_server.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/fit/defer.h>
#include <lib/inspect/testing/cpp/inspect.h>
#include <lib/sync/cpp/completion.h>

#include <atomic>

#include <gmock/gmock.h>
#include <gtest/gtest.h>
#include <usb-inspect/usb-inspect-test-helper.h>
#include <usb/descriptors.h>

#include "src/devices/usb/lib/usb-endpoint/testing/fake-usb-endpoint-server.h"
#include "src/lib/testing/predicates/status.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace usb_cdc_function {

// UsbCdcTestHelper exposes hooks to inspect private endpoint state for tests.
class UsbCdcTestHelper {
 public:
  // Simulates request recycling where all requests in the interrupt endpoint's free request
  // pool have a stale size of 8 bytes (matching network_notification).
  static void PrepareRecycledInterruptRequestsForTesting(UsbCdcFunction& driver) {
    std::vector<usb::FidlRequest> reqs;
    while (auto req = driver.intr_ep_.GetRequest()) {
      reqs.push_back(std::move(*req));
    }
    ZX_ASSERT_MSG(reqs.size() >= 2, "intr_ep_ must have at least 2 requests allocated");
    for (auto& req : reqs) {
      ZX_ASSERT_MSG(req->data().has_value() && !req->data()->empty(),
                    "request must have initialized buffer regions");
      req->data()->at(0).size(sizeof(usb_cdc_notification_t));
      driver.intr_ep_.PutRequest(std::move(req));
    }
  }
};

namespace {

constexpr uint8_t kBulkOutEp = 1;
constexpr uint8_t kBulkInEp = 2;
constexpr uint8_t kIntrEp = 3;
constexpr uint8_t kCommInterface = 0;
constexpr uint8_t kDataInterface = 1;

class FakeNetworkDeviceIfc : public fidl::testing::WireTestBase<fnetdev::NetworkDeviceIfc> {
 public:
  FakeNetworkDeviceIfc() = default;

  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {
    ADD_FAILURE() << "FakeNetworkDeviceIfc not implemented: " << name;
    if (completer.is_reply_needed()) {
      completer.Close(ZX_ERR_NOT_SUPPORTED);
    }
  }

  void AddPort(fnetdev::wire::NetworkDeviceIfcAddPortRequest* request, fdf::Arena& arena,
               AddPortCompleter::Sync& completer) override {
    fit::function<void()> callback;
    {
      std::lock_guard<std::mutex> guard(lock_);
      port_id_ = request->id;
      port_ = std::move(request->port);
      callback = on_add_port_.share();
    }
    completer.ToAsync().buffer(arena).Reply(ZX_OK);
    if (callback) {
      callback();
    }
  }

  void CompleteRx(fnetdev::wire::NetworkDeviceIfcCompleteRxRequest* request, fdf::Arena& arena,
                  CompleteRxCompleter::Sync& completer) override {
    fit::function<void()> callback;
    {
      std::lock_guard<std::mutex> guard(lock_);
      for (const auto& result : request->rx) {
        completed_rx_.push(fidl::ToNatural(result));
      }
      callback = on_complete_rx_.share();
    }
    if (callback) {
      callback();
    }
  }

  void CompleteTx(fnetdev::wire::NetworkDeviceIfcCompleteTxRequest* request, fdf::Arena& arena,
                  CompleteTxCompleter::Sync& completer) override {
    fit::function<void()> callback;
    {
      std::lock_guard<std::mutex> guard(lock_);
      for (const auto& result : request->tx) {
        completed_tx_.push(result);
      }
      callback = on_complete_tx_.share();
    }
    if (callback) {
      callback();
    }
  }

  void PortStatusChanged(fnetdev::wire::NetworkDeviceIfcPortStatusChangedRequest* request,
                         fdf::Arena& arena, PortStatusChangedCompleter::Sync& completer) override {}

  bool HasPort() {
    std::lock_guard<std::mutex> guard(lock_);
    return port_.is_valid();
  }

  fdf::ClientEnd<fnetdev::NetworkPort> TakePort() {
    std::lock_guard<std::mutex> guard(lock_);
    return std::move(port_);
  }

  void set_on_add_port(fit::function<void()> callback) {
    std::lock_guard<std::mutex> guard(lock_);
    on_add_port_ = std::move(callback);
  }
  void set_on_complete_tx(fit::function<void()> callback) {
    std::lock_guard<std::mutex> guard(lock_);
    on_complete_tx_ = std::move(callback);
  }
  void set_on_complete_rx(fit::function<void()> callback) {
    std::lock_guard<std::mutex> guard(lock_);
    on_complete_rx_ = std::move(callback);
  }

  std::optional<fnetdev::wire::TxResult> PopCompleteTx() {
    std::lock_guard<std::mutex> guard(lock_);
    if (completed_tx_.empty()) {
      return std::nullopt;
    }
    auto tx = std::move(completed_tx_.front());
    completed_tx_.pop();
    return tx;
  }
  std::optional<fnetdev::RxBuffer> PopCompleteRx() {
    std::lock_guard<std::mutex> guard(lock_);
    if (completed_rx_.empty()) {
      return std::nullopt;
    }
    auto rx = std::move(completed_rx_.front());
    completed_rx_.pop();
    return rx;
  }

 private:
  std::mutex lock_;
  uint8_t port_id_;
  fdf::ClientEnd<fnetdev::NetworkPort> port_;
  fit::function<void()> on_add_port_;
  fit::function<void()> on_complete_tx_;
  fit::function<void()> on_complete_rx_;
  std::queue<fnetdev::wire::TxResult> completed_tx_;
  std::queue<fnetdev::RxBuffer> completed_rx_;
};

class ClosableEndpoint : public fake_usb_endpoint::FakeEndpoint {
 public:
  // Unbinds the active FIDL server binding for the endpoint, simulating an abrupt
  // transport closure or peer disconnection.
  void Close() {
    std::optional<fidl::ServerBindingRef<fuchsia_hardware_usb_endpoint::Endpoint>> local_binding;
    {
      std::lock_guard<std::mutex> guard(lock_);
      local_binding = binding_ref_;
      binding_ref_.reset();
    }
    if (local_binding) {
      local_binding->Unbind();
    }
  }

  void set_register_vmo_limit(std::optional<size_t> limit) {
    std::lock_guard<std::mutex> guard(lock_);
    register_vmo_limit_ = limit;
  }

  void RegisterVmos(RegisterVmosRequest& request, RegisterVmosCompleter::Sync& completer) override {
    std::optional<size_t> limit;
    {
      std::lock_guard<std::mutex> guard(lock_);
      limit = register_vmo_limit_;
    }
    if (limit.has_value() && request.vmo_ids().size() > *limit) {
      request.vmo_ids().resize(*limit);
    }
    fake_usb_endpoint::FakeEndpoint::RegisterVmos(request, completer);
  }

 private:
  std::optional<size_t> register_vmo_limit_;
};

class FakeUsbFunction
    : public fake_usb_endpoint::FakeUsbFidlProvider<fuchsia_hardware_usb_function::UsbFunction,
                                                    ClosableEndpoint> {
 public:
  using Base = fake_usb_endpoint::FakeUsbFidlProvider<fuchsia_hardware_usb_function::UsbFunction,
                                                      ClosableEndpoint>;
  using Base::Base;

  void Configure(
      fidl::Request<fuchsia_hardware_usb_function::UsbFunction::Configure>& request,
      fidl::internal::NaturalCompleter<fuchsia_hardware_usb_function::UsbFunction::Configure>::Sync&
          completer) override {
    fit::callback<void()> callback;
    {
      std::lock_guard<std::mutex> guard(lock_);
      configuration_ = request.configuration();
      interface_ = std::move(request.iface());
      callback = std::move(on_configure_);
    }
    completer.Reply(fit::ok());
    if (callback) {
      std::move(callback)();
    }
  }

  void AllocResources(
      fidl::Request<fuchsia_hardware_usb_function::UsbFunction::AllocResources>& request,
      fidl::internal::NaturalCompleter<
          fuchsia_hardware_usb_function::UsbFunction::AllocResources>::Sync& completer) override {
    fuchsia_hardware_usb_function::UsbFunctionAllocResourcesResponse response;
    ASSERT_EQ(request.endpoints().size(), 3u);
    ASSERT_EQ(request.interface_count(), 2u);
    ASSERT_EQ(request.strings().size(), 1u);
    response.interface_nums() = {kCommInterface, kDataInterface};
    response.endpoint_addrs() = {kIntrEp, kBulkInEp, kBulkOutEp};
    response.string_indices() = {1};
    for (size_t i = 0; i < 3; i++) {
      fidl::ServerEnd ep = std::move(request.endpoints()[i].endpoint());
      fake_endpoint(response.endpoint_addrs()[i]).Connect(dispatcher(), std::move(ep));
    }
    completer.Reply(fit::ok(std::move(response)));
  }

  void ConfigureEndpoint(
      fidl::Request<fuchsia_hardware_usb_function::UsbFunction::ConfigureEndpoint>& request,
      fidl::internal::NaturalCompleter<
          fuchsia_hardware_usb_function::UsbFunction::ConfigureEndpoint>::Sync& completer)
      override {
    zx_status_t status = ZX_OK;
    {
      std::lock_guard<std::mutex> guard(lock_);
      auto it = configure_endpoint_status_.find(request.endpoint_address());
      if (it != configure_endpoint_status_.end()) {
        status = it->second;
      }
    }
    if (status != ZX_OK) {
      completer.Reply(fit::as_error(status));
      return;
    }
    Base::ConfigureEndpoint(request, completer);
  }

  void SetConfigureEndpointStatus(uint8_t ep_addr, zx_status_t status) {
    std::lock_guard<std::mutex> guard(lock_);
    configure_endpoint_status_[ep_addr] = status;
  }

  fidl::ClientEnd<fuchsia_hardware_usb_function::UsbFunctionInterface> TakeInterface() {
    std::lock_guard<std::mutex> guard(lock_);
    return std::move(interface_);
  }

  void set_on_configure(fit::callback<void()> callback) {
    std::lock_guard<std::mutex> guard(lock_);
    on_configure_ = std::move(callback);
  }

  std::vector<uint8_t> configuration() {
    std::lock_guard<std::mutex> guard(lock_);
    return configuration_;
  }

 private:
  std::mutex lock_;
  std::vector<uint8_t> configuration_;
  fidl::ClientEnd<fuchsia_hardware_usb_function::UsbFunctionInterface> interface_;
  fit::callback<void()> on_configure_;
  std::map<uint8_t, zx_status_t> configure_endpoint_status_;
};

class Environment : public fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    async_dispatcher_t* dispatcher = fdf::Dispatcher::GetCurrent()->async_dispatcher();

    device_server_.Initialize("default", std::nullopt);
    zx_status_t status = device_server_.Serve(dispatcher, &to_driver_vfs);
    if (status != ZX_OK) {
      return zx::error(status);
    }

    fuchsia_hardware_usb_function::UsbFunctionService::InstanceHandler handler({
        .device = usb_function_bindings_.CreateHandler(&fake_usb_fidl_, dispatcher,
                                                       fidl::kIgnoreBindingClosure),
    });

    if (mac_address_.has_value()) {
      if (zx::result result =
              metadata_server_.Serve(to_driver_vfs, dispatcher, mac_address_.value());
          result.is_error()) {
        return result.take_error();
      }
    }

    if (zx::result result =
            to_driver_vfs.AddService<fuchsia_hardware_usb_function::UsbFunctionService>(
                std::move(handler));
        result.is_error()) {
      return result.take_error();
    }

    return zx::ok();
  }

  using FakeUsbFidl = FakeUsbFunction;

  compat::DeviceServer device_server_;
  FakeUsbFunction fake_usb_fidl_{fdf::Dispatcher::GetCurrent()->async_dispatcher()};
  fidl::ServerBindingGroup<fuchsia_hardware_usb_function::UsbFunction> usb_function_bindings_;
  fdf_metadata::MetadataServer<fuchsia_boot_metadata::MacAddressMetadata> metadata_server_;
  FakeNetworkDeviceIfc fake_ifc_;
  std::optional<fuchsia_boot_metadata::MacAddressMetadata> mac_address_;
};

class UsbCdcTestConfig final {
 public:
  using DriverType = UsbCdcFunction;
  using EnvironmentType = Environment;
};

class UsbCdcTest : public ::testing::Test {
 public:
  static constexpr fdf_arena_tag_t kArenaTag = 'TEST';
  static constexpr std::array<uint8_t, 6> kTestMac = {0, 1, 2, 3, 4, 5};

  virtual void ConfigureMetadata(Environment& env) {
    env.mac_address_ =
        fuchsia_boot_metadata::MacAddressMetadata{{.mac_address = {{{.octets = kTestMac}}}}};
  }

  void SetUp() override {
    auto endpoints = fdf::CreateEndpoints<fnetdev::NetworkDeviceIfc>();
    auto port_ready = std::make_shared<libsync::Completion>();
    auto function_configured = std::make_shared<libsync::Completion>();
    driver_test_.RunInEnvironmentTypeContext([this, server = std::move(endpoints->server),
                                              port_ready,
                                              function_configured](Environment& env) mutable {
      ConfigureMetadata(env);
      fdf::BindServer(fdf::Dispatcher::GetCurrent()->get(), std::move(server), &env.fake_ifc_);
      env.fake_ifc_.set_on_add_port([port_ready]() { port_ready->Signal(); });
      env.fake_usb_fidl_.set_on_configure(
          [function_configured]() { function_configured->Signal(); });
    });

    auto start_result = driver_test_.StartDriver();
    if (start_result.is_error()) {
      driver_stopped_ = true;
    }
    if (!expect_start_success_) {
      ASSERT_TRUE(start_result.is_error());
      return;
    }
    ASSERT_OK(start_result.status_value());

    // Connect to the driver
    auto connect_result = driver_test_.Connect<fnetdev::Service::NetworkDeviceImpl>();
    ASSERT_OK(connect_result.status_value());

    fdf::Arena arena(kArenaTag);
    net_impl_client_.Bind(std::move(connect_result.value()));
    auto init_result = net_impl_client_.buffer(arena)->Init(std::move(endpoints->client));
    ASSERT_OK(init_result.status());
    ASSERT_OK(init_result->s);

    ASSERT_OK(port_ready->Wait(zx::deadline_after(zx::sec(5))));
    ASSERT_OK(function_configured->Wait(zx::deadline_after(zx::sec(5))));

    driver_test_.RunInEnvironmentTypeContext([this](Environment& env) {
      EXPECT_TRUE(env.fake_ifc_.HasPort());
      net_port_client_.Bind(env.fake_ifc_.TakePort());
      function_client_.Bind(env.fake_usb_fidl_.TakeInterface());
    });
    driver_test_.RunInDriverContext([](UsbCdcFunction& driver) {
      EXPECT_EQ(driver.InterruptAddress(), kIntrEp);
      EXPECT_EQ(driver.BulkInAddress(), kBulkInEp);
      EXPECT_EQ(driver.BulkOutAddress(), kBulkOutEp);
    });
  }

  void TearDown() override {
    driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
      env.fake_ifc_.set_on_complete_rx(nullptr);
      env.fake_ifc_.set_on_complete_tx(nullptr);
    });
    if (!driver_stopped_) {
      ASSERT_OK(driver_test_.StopDriver().status_value());
      driver_stopped_ = true;
    }
  }

  static constexpr uint8_t kVmoId = 1;

  void StartNetworkDevice() {
    fdf::Arena arena(kArenaTag);
    auto start_result = net_impl_client_.buffer(arena)->Start();
    ASSERT_OK(start_result.status());
    ASSERT_OK(start_result->s);
  }

  void ExecuteMockNetworkTransaction(uint32_t buffer_id, size_t length, zx_status_t expected_status,
                                     fit::function<void()> middle_action = nullptr) {
    fdf::Arena arena(kArenaTag);
    auto tx_completed = std::make_shared<libsync::Completion>();
    driver_test_.RunInEnvironmentTypeContext([&](Environment& env) {
      env.fake_ifc_.set_on_complete_tx([tx_completed]() { tx_completed->Signal(); });
    });
    auto cleanup = fit::defer([&]() {
      driver_test_.RunInEnvironmentTypeContext(
          [&](Environment& env) { env.fake_ifc_.set_on_complete_tx(nullptr); });
    });

    fnetdev::wire::BufferRegion region = {
        .vmo = kVmoId,
        .offset = 0,
        .length = length,
    };
    fnetdev::wire::TxBuffer tx_buffer{
        .id = buffer_id,
        .data = fidl::VectorView<fnetdev::wire::BufferRegion>::FromExternal(&region, 1),
    };
    ASSERT_OK(net_impl_client_.buffer(arena)
                  ->QueueTx(fidl::VectorView<fnetdev::wire::TxBuffer>::FromExternal(&tx_buffer, 1))
                  .status());

    if (middle_action) {
      driver_test_.RunInDriverContext([](UsbCdcFunction& driver) {});
      driver_test_.RunInEnvironmentTypeContext(
          [&](Environment& env) { EXPECT_FALSE(env.fake_ifc_.PopCompleteTx().has_value()); });
      EXPECT_STATUS(tx_completed->Wait(zx::time::infinite_past()), ZX_ERR_TIMED_OUT);
      middle_action();
    }

    ASSERT_OK(tx_completed->Wait(zx::deadline_after(zx::sec(5))));
    driver_test_.RunInEnvironmentTypeContext([&](Environment& env) {
      std::optional complete = env.fake_ifc_.PopCompleteTx();
      ASSERT_TRUE(complete.has_value());
      EXPECT_EQ(complete->id, buffer_id);
      EXPECT_EQ(complete->status, expected_status);
    });
  }

  void SetConfiguredAndEnable() {
    ASSERT_TRUE(function_client_.is_valid());
    {
      fidl::Result result = function_client_->SetConfigured({{
          .configured = true,
          .speed = fdescriptor::UsbSpeed::kHigh,
      }});
      ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
    }
    {
      fidl::Result result = function_client_->SetInterface({{
          .interface = kDataInterface,
          .alt_setting = 1,
      }});
      ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
    }
  }

 protected:
  fdf_testing::BackgroundDriverTest<UsbCdcTestConfig> driver_test_;
  fdf::WireSyncClient<fnetdev::NetworkDeviceImpl> net_impl_client_;
  fdf::WireSyncClient<fnetdev::NetworkPort> net_port_client_;
  fidl::SyncClient<fuchsia_hardware_usb_function::UsbFunctionInterface> function_client_;
  bool driver_stopped_ = false;
  bool expect_start_success_ = true;
};

// Validates that GetInfo returns the expected TX and RX buffer queue depths for the driver.
TEST_F(UsbCdcTest, GetInfo) {
  fdf::Arena arena(kArenaTag);
  auto result = net_impl_client_.buffer(arena)->GetInfo();
  ASSERT_OK(result.status());
  EXPECT_EQ(result->info.tx_depth(), UsbCdcFunction::kTxDepth);
  EXPECT_EQ(result->info.rx_depth(), UsbCdcFunction::kRxDepth);
}

// Validates that GetMac retrieves the provisioned Ethernet MAC address from boot metadata.
TEST_F(UsbCdcTest, GetMac) {
  StartNetworkDevice();

  fdf::Arena arena(kArenaTag);
  auto result = net_port_client_.buffer(arena)->GetMac();
  ASSERT_OK(result.status());
  ASSERT_TRUE(result->mac_ifc.is_valid());

  fdf::WireSyncClient<fnetdev::MacAddr> mac_client;
  mac_client.Bind(std::move(result->mac_ifc));

  auto mac_result = mac_client.buffer(arena)->GetAddress();
  ASSERT_OK(mac_result.status());

  // TODO(https://fxbug.dev/476474119): The driver is currently flipping MAC
  // addresses, we should always use the local mac address provided by the
  // metadata and offer the other one to the host.
  std::array<uint8_t, 6> expected_mac = kTestMac;
  expected_mac[5] ^= 0x01;
  EXPECT_THAT(mac_result->mac.octets, testing::ElementsAreArray(expected_mac));
}

// Validates that transmit packet requests are immediately rejected when the driver is offline.
TEST_F(UsbCdcTest, TxFailsIfOffline) {
  StartNetworkDevice();

  constexpr uint32_t kBufferId = 100;

  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(4096, 0, &vmo));
  uint8_t data[] = {0xAA, 0xBB, 0xCC, 0xDD};
  ASSERT_OK(vmo.write(data, 0, sizeof(data)));
  fdf::Arena arena(kArenaTag);
  auto prepare_result = net_impl_client_.buffer(arena)->PrepareVmo(kVmoId, std::move(vmo));
  ASSERT_OK(prepare_result.status());
  ASSERT_OK(prepare_result->s);

  ASSERT_NO_FATAL_FAILURE(ExecuteMockNetworkTransaction(kBufferId, sizeof(data), ZX_ERR_BAD_STATE));
}

// Validates end-to-end transmit data packet transfer from network device to the USB bulk IN
// endpoint.
TEST_F(UsbCdcTest, QueueTx) {
  StartNetworkDevice();
  ASSERT_NO_FATAL_FAILURE(SetConfiguredAndEnable());

  constexpr uint32_t kBufferId = 100;

  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(4096, 0, &vmo));
  uint8_t data[] = {0xAA, 0xBB, 0xCC, 0xDD};
  ASSERT_OK(vmo.write(data, 0, sizeof(data)));
  fdf::Arena arena(kArenaTag);
  auto prepare_result = net_impl_client_.buffer(arena)->PrepareVmo(kVmoId, std::move(vmo));
  ASSERT_OK(prepare_result.status());
  ASSERT_OK(prepare_result->s);

  auto trigger_usb = [&]() {
    driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
      env.fake_usb_fidl_.fake_endpoint(kBulkInEp).RequestComplete(ZX_OK, sizeof(data));
    });
  };
  ASSERT_NO_FATAL_FAILURE(
      ExecuteMockNetworkTransaction(kBufferId, sizeof(data), ZX_OK, trigger_usb));
}

// Validates end-to-end receive data packet transfer from the USB bulk OUT endpoint to network
// buffers.
TEST_F(UsbCdcTest, Rx) {
  StartNetworkDevice();
  ASSERT_NO_FATAL_FAILURE(SetConfiguredAndEnable());

  auto rx_completed = std::make_shared<libsync::Completion>();
  driver_test_.RunInEnvironmentTypeContext([rx_completed](Environment& env) {
    env.fake_ifc_.set_on_complete_rx([rx_completed]() { rx_completed->Signal(); });
  });

  constexpr size_t kDataSize1 = 54;
  constexpr size_t kDataSize2 = 250;
  constexpr uint8_t kBufferId1 = 201;
  constexpr uint8_t kBufferId2 = 202;

  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(4096, 0, &vmo));
  fdf::Arena arena(kArenaTag);
  auto prepare_result = net_impl_client_.buffer(arena)->PrepareVmo(kVmoId, std::move(vmo));
  ASSERT_OK(prepare_result.status());
  ASSERT_OK(prepare_result->s);

  {
    fnetdev::wire::RxSpaceBuffer buffer = {
        .id = kBufferId1,
        .region = {.vmo = kVmoId, .offset = 0, .length = 2048},
    };

    ASSERT_OK(
        net_impl_client_.buffer(arena)
            ->QueueRxSpace(fidl::VectorView<fnetdev::wire::RxSpaceBuffer>::FromExternal(&buffer, 1))
            .status());
  }

  driver_test_.RunInDriverContext([](UsbCdcFunction& driver) {});
  driver_test_.RunInEnvironmentTypeContext(
      [&](Environment& env) { EXPECT_FALSE(env.fake_ifc_.PopCompleteRx().has_value()); });
  EXPECT_STATUS(rx_completed->Wait(zx::time::infinite_past()), ZX_ERR_TIMED_OUT);

  // Complete 2 requests, but we only have one rx space already queued.
  // The pending request can be completed later.
  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    env.fake_usb_fidl_.fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, kDataSize1);
    env.fake_usb_fidl_.fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, kDataSize2);
  });

  ASSERT_OK(rx_completed->Wait(zx::deadline_after(zx::sec(5))));

  driver_test_.RunInEnvironmentTypeContext([&](Environment& env) {
    auto buffer = env.fake_ifc_.PopCompleteRx();
    ASSERT_TRUE(buffer.has_value());
    EXPECT_EQ(buffer->meta().port(), UsbCdcFunction::kPortId);
    EXPECT_EQ(buffer->meta().frame_type(), fuchsia_hardware_network::wire::FrameType::kEthernet);
    ASSERT_EQ(buffer->data().size(), 1u);
    auto& data = buffer->data()[0];
    EXPECT_EQ(data.offset(), 0u);
    EXPECT_EQ(data.length(), kDataSize1);
    EXPECT_EQ(data.id(), kBufferId1);
  });

  ASSERT_TRUE(driver_test_.runtime().RunWithTimeoutOrUntil(
      [&]() {
        bool ready = false;
        driver_test_.RunInDriverContext(
            [&ready](UsbCdcFunction& driver) { ready = driver.HasPendingRxCompletions(); });
        return ready;
      },
      zx::sec(5)));
  driver_test_.RunInEnvironmentTypeContext(
      [&](Environment& env) { EXPECT_FALSE(env.fake_ifc_.PopCompleteRx().has_value()); });

  rx_completed->Reset();

  {
    fnetdev::wire::RxSpaceBuffer buffer = {
        .id = kBufferId2,
        .region = {.vmo = kVmoId, .offset = 0, .length = 2048},
    };

    ASSERT_OK(
        net_impl_client_.buffer(arena)
            ->QueueRxSpace(fidl::VectorView<fnetdev::wire::RxSpaceBuffer>::FromExternal(&buffer, 1))
            .status());
  }

  ASSERT_OK(rx_completed->Wait(zx::deadline_after(zx::sec(5))));

  driver_test_.RunInEnvironmentTypeContext([&](Environment& env) {
    auto buffer = env.fake_ifc_.PopCompleteRx();
    ASSERT_TRUE(buffer.has_value());
    EXPECT_EQ(buffer->meta().port(), UsbCdcFunction::kPortId);
    EXPECT_EQ(buffer->meta().frame_type(), fuchsia_hardware_network::wire::FrameType::kEthernet);
    ASSERT_EQ(buffer->data().size(), 1u);
    auto& data = buffer->data()[0];
    EXPECT_EQ(data.offset(), 0u);
    EXPECT_EQ(data.length(), kDataSize2);
    EXPECT_EQ(data.id(), kBufferId2);
  });
}

// Validates that stopping the network device drains and cancels all active in-flight transactions.
TEST_F(UsbCdcTest, Stop) {
  StartNetworkDevice();
  ASSERT_NO_FATAL_FAILURE(SetConfiguredAndEnable());

  constexpr uint8_t kRxBufferId = 2;
  constexpr uint8_t kTxBufferId = 3;

  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(4096, 0, &vmo));
  fdf::Arena arena(kArenaTag);
  auto prepare_result = net_impl_client_.buffer(arena)->PrepareVmo(kVmoId, std::move(vmo));
  ASSERT_OK(prepare_result.status());
  ASSERT_OK(prepare_result->s);

  fnetdev::wire::RxSpaceBuffer rx_buffer = {
      .id = kRxBufferId,
      .region = {.vmo = kVmoId, .offset = 0, .length = 2048},
  };

  auto rx_completed = std::make_shared<libsync::Completion>();
  driver_test_.RunInEnvironmentTypeContext([rx_completed](Environment& env) {
    env.fake_ifc_.set_on_complete_rx([rx_completed]() { rx_completed->Signal(); });
  });

  ASSERT_OK(net_impl_client_.buffer(arena)
                ->QueueRxSpace(
                    fidl::VectorView<fnetdev::wire::RxSpaceBuffer>::FromExternal(&rx_buffer, 1))
                .status());
  driver_test_.RunInDriverContext([](UsbCdcFunction& driver) {});
  driver_test_.RunInEnvironmentTypeContext(
      [&](Environment& env) { EXPECT_FALSE(env.fake_ifc_.PopCompleteRx().has_value()); });
  EXPECT_STATUS(rx_completed->Wait(zx::time::infinite_past()), ZX_ERR_TIMED_OUT);

  auto trigger_stop = [&]() {
    auto result = net_impl_client_.buffer(arena)->Stop();
    ASSERT_OK(result.status());
  };
  ASSERT_NO_FATAL_FAILURE(
      ExecuteMockNetworkTransaction(kTxBufferId, 2048, ZX_ERR_CANCELED, trigger_stop));

  ASSERT_OK(rx_completed->Wait(zx::deadline_after(zx::sec(5))));

  // All in flight transactions should complete on stop.
  driver_test_.RunInEnvironmentTypeContext([&](Environment& env) {
    auto rx = env.fake_ifc_.PopCompleteRx();
    ASSERT_TRUE(rx.has_value());
    ASSERT_EQ(rx->data().size(), 1u);
    EXPECT_EQ(rx->data()[0].id(), kRxBufferId);
  });
}

// Validates that unconfiguring the USB function (SetConfigured(false)) while NetworkDeviceImpl is
// started retains queued RX space buffers rather than bouncing them back to netdevice, and only
// returns them with length 0 when NetworkDeviceImpl::Stop() is called.
TEST_F(UsbCdcTest, UnconfigureRetainsRxSpaceUntilStop) {
  StartNetworkDevice();
  ASSERT_NO_FATAL_FAILURE(SetConfiguredAndEnable());

  constexpr uint8_t kRxBufferId = 2;

  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(4096, 0, &vmo));
  fdf::Arena arena(kArenaTag);
  auto prepare_result = net_impl_client_.buffer(arena)->PrepareVmo(kVmoId, std::move(vmo));
  ASSERT_OK(prepare_result.status());
  ASSERT_OK(prepare_result->s);

  fnetdev::wire::RxSpaceBuffer rx_buffer = {
      .id = kRxBufferId,
      .region = {.vmo = kVmoId, .offset = 0, .length = 2048},
  };

  auto rx_completed = std::make_shared<libsync::Completion>();
  driver_test_.RunInEnvironmentTypeContext([rx_completed](Environment& env) {
    env.fake_ifc_.set_on_complete_rx([rx_completed]() { rx_completed->Signal(); });
  });

  ASSERT_OK(net_impl_client_.buffer(arena)
                ->QueueRxSpace(
                    fidl::VectorView<fnetdev::wire::RxSpaceBuffer>::FromExternal(&rx_buffer, 1))
                .status());

  // Synchronize with the driver runtime to ensure QueueRxSpace has been fully processed.
  driver_test_.RunInDriverContext([](UsbCdcFunction& driver) {});
  driver_test_.RunInEnvironmentTypeContext(
      [&](Environment& env) { EXPECT_FALSE(env.fake_ifc_.PopCompleteRx().has_value()); });
  EXPECT_STATUS(rx_completed->Wait(zx::time::infinite_past()), ZX_ERR_TIMED_OUT);

  // Unconfigure USB. Because NetworkDeviceImpl is still started, the RX space buffer should be
  // retained across link transitions and NOT bounced back with length 0.
  {
    ASSERT_TRUE(function_client_.is_valid());
    fidl::Result result = function_client_->SetConfigured({{
        .configured = false,
        .speed = fuchsia_hardware_usb_descriptor::UsbSpeed::kUndefined,
    }});
    ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
  }
  driver_test_.RunInDriverContext([](UsbCdcFunction& driver) {});
  driver_test_.RunInEnvironmentTypeContext(
      [&](Environment& env) { EXPECT_FALSE(env.fake_ifc_.PopCompleteRx().has_value()); });
  EXPECT_STATUS(rx_completed->Wait(zx::time::infinite_past()), ZX_ERR_TIMED_OUT);

  // Stopping NetworkDeviceImpl must return the retained RX space buffer with length 0.
  auto stop_result = net_impl_client_.buffer(arena)->Stop();
  ASSERT_OK(stop_result.status());
  ASSERT_OK(rx_completed->Wait(zx::deadline_after(zx::sec(5))));

  driver_test_.RunInEnvironmentTypeContext([&](Environment& env) {
    auto rx = env.fake_ifc_.PopCompleteRx();
    ASSERT_TRUE(rx.has_value());
    ASSERT_EQ(rx->data().size(), 1u);
    EXPECT_EQ(rx->data()[0].id(), kRxBufferId);
    EXPECT_EQ(rx->data()[0].length(), 0u);
  });
}

TEST_F(UsbCdcTest, QueueRxSpaceWhileOfflineHoldsBuffersAndReturnsOnStop) {
  // Start the device. In this default state, the device is _not_ online.
  constexpr uint8_t kRxBufferId = 42;
  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(4096, 0, &vmo));
  fdf::Arena arena(kArenaTag);
  StartNetworkDevice();
  auto prepare_result = net_impl_client_.buffer(arena)->PrepareVmo(kVmoId, std::move(vmo));
  ASSERT_OK(prepare_result.status());
  ASSERT_OK(prepare_result->s);

  auto rx_completed = std::make_shared<libsync::Completion>();
  driver_test_.RunInEnvironmentTypeContext([rx_completed](Environment& env) {
    env.fake_ifc_.set_on_complete_rx([rx_completed]() { rx_completed->Signal(); });
  });

  // In this offline state, queue an RX buffer. Then synchronize with the driver
  // runtime to ensure QueueRxSpace() has been fully processed.
  fnetdev::wire::RxSpaceBuffer rx_buffer = {
      .id = kRxBufferId,
      .region = {.vmo = kVmoId, .offset = 0, .length = 2048},
  };
  ASSERT_OK(net_impl_client_.buffer(arena)
                ->QueueRxSpace(
                    fidl::VectorView<fnetdev::wire::RxSpaceBuffer>::FromExternal(&rx_buffer, 1))
                .status());
  driver_test_.RunInDriverContext([](UsbCdcFunction& driver) {});

  // Verify that the driver did _not_ call CompleteRx().
  driver_test_.RunInEnvironmentTypeContext(
      [&](Environment& env) { EXPECT_FALSE(env.fake_ifc_.PopCompleteRx().has_value()); });
  EXPECT_STATUS(rx_completed->Wait(zx::time::infinite_past()), ZX_ERR_TIMED_OUT);

  // Stop the network device and wait for the one-way CompleteRx() call to arrive
  // at the environment dispatcher.
  auto stop_result = net_impl_client_.buffer(arena)->Stop();
  ASSERT_OK(stop_result.status());
  ASSERT_OK(rx_completed->Wait(zx::deadline_after(zx::sec(5))));

  // Verify that, as part of Stop()-ing, the driver returned the RX buffer to
  // the interface.
  driver_test_.RunInEnvironmentTypeContext([&](Environment& env) {
    auto rx = env.fake_ifc_.PopCompleteRx();
    ASSERT_TRUE(rx.has_value());
    ASSERT_EQ(rx->data().size(), 1u);
    EXPECT_EQ(rx->data()[0].id(), kRxBufferId);
    EXPECT_EQ(rx->data()[0].length(), 0u);
  });
}

TEST_F(UsbCdcTest, QueueRxSpaceWhileOfflineHoldsBuffersAndUsesWhenOnlined) {
  // Start the device. In this default state, the device is _not_ online.
  constexpr uint8_t kRxBufferId = 42;
  constexpr size_t kRxPacketSize = 64;
  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(4096, 0, &vmo));
  fdf::Arena arena(kArenaTag);
  StartNetworkDevice();
  auto prepare_result = net_impl_client_.buffer(arena)->PrepareVmo(kVmoId, std::move(vmo));
  ASSERT_OK(prepare_result.status());
  ASSERT_OK(prepare_result->s);

  auto rx_completed = std::make_shared<libsync::Completion>();
  driver_test_.RunInEnvironmentTypeContext([rx_completed](Environment& env) {
    env.fake_ifc_.set_on_complete_rx([rx_completed]() { rx_completed->Signal(); });
  });

  // In this offline state, queue an RX buffer. Then synchronize with the driver
  // runtime to ensure QueueRxSpace() has been fully processed.
  fnetdev::wire::RxSpaceBuffer rx_buffer = {
      .id = kRxBufferId,
      .region = {.vmo = kVmoId, .offset = 0, .length = 2048},
  };
  ASSERT_OK(net_impl_client_.buffer(arena)
                ->QueueRxSpace(
                    fidl::VectorView<fnetdev::wire::RxSpaceBuffer>::FromExternal(&rx_buffer, 1))
                .status());
  driver_test_.RunInDriverContext([](UsbCdcFunction& driver) {});

  // Verify that the driver did _not_ call CompleteRx().
  driver_test_.RunInEnvironmentTypeContext(
      [&](Environment& env) { EXPECT_FALSE(env.fake_ifc_.PopCompleteRx().has_value()); });
  EXPECT_STATUS(rx_completed->Wait(zx::time::infinite_past()), ZX_ERR_TIMED_OUT);

  // Bring the device online. The held RX space buffer should be retained across
  // SetConfigured(true) and SetInterface(1) without being bounced back empty.
  ASSERT_NO_FATAL_FAILURE(SetConfiguredAndEnable());
  driver_test_.RunInDriverContext([](UsbCdcFunction& driver) {});
  driver_test_.RunInEnvironmentTypeContext(
      [&](Environment& env) { EXPECT_FALSE(env.fake_ifc_.PopCompleteRx().has_value()); });
  EXPECT_STATUS(rx_completed->Wait(zx::time::infinite_past()), ZX_ERR_TIMED_OUT);

  // Complete a USB RX packet on kBulkOutEp and verify the retained RX buffer is immediately used.
  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    env.fake_usb_fidl_.fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, kRxPacketSize);
  });
  ASSERT_OK(rx_completed->Wait(zx::deadline_after(zx::sec(5))));

  driver_test_.RunInEnvironmentTypeContext([&](Environment& env) {
    auto rx = env.fake_ifc_.PopCompleteRx();
    ASSERT_TRUE(rx.has_value());
    ASSERT_EQ(rx->data().size(), 1u);
    EXPECT_EQ(rx->data()[0].id(), kRxBufferId);
    EXPECT_EQ(rx->data()[0].length(), kRxPacketSize);
  });
}

TEST_F(UsbCdcTest, QueueRxSpaceBeforeStartOrAfterStopReturnsImmediately) {
  constexpr uint8_t kRxBufferId1 = 43;
  constexpr uint8_t kRxBufferId2 = 44;
  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(4096, 0, &vmo));
  fdf::Arena arena(kArenaTag);
  auto prepare_result = net_impl_client_.buffer(arena)->PrepareVmo(kVmoId, std::move(vmo));
  ASSERT_OK(prepare_result.status());
  ASSERT_OK(prepare_result->s);

  auto rx_completed = std::make_shared<libsync::Completion>();
  driver_test_.RunInEnvironmentTypeContext([rx_completed](Environment& env) {
    env.fake_ifc_.set_on_complete_rx([rx_completed]() { rx_completed->Signal(); });
  });

  // 1. Before NetworkDeviceImpl::Start(), QueueRxSpace must immediately complete with length 0.
  fnetdev::wire::RxSpaceBuffer rx_buffer1 = {
      .id = kRxBufferId1,
      .region = {.vmo = kVmoId, .offset = 0, .length = 2048},
  };
  ASSERT_OK(net_impl_client_.buffer(arena)
                ->QueueRxSpace(
                    fidl::VectorView<fnetdev::wire::RxSpaceBuffer>::FromExternal(&rx_buffer1, 1))
                .status());
  ASSERT_OK(rx_completed->Wait(zx::deadline_after(zx::sec(5))));

  driver_test_.RunInEnvironmentTypeContext([&](Environment& env) {
    auto rx = env.fake_ifc_.PopCompleteRx();
    ASSERT_TRUE(rx.has_value());
    ASSERT_EQ(rx->data().size(), 1u);
    EXPECT_EQ(rx->data()[0].id(), kRxBufferId1);
    EXPECT_EQ(rx->data()[0].length(), 0u);
  });

  rx_completed->Reset();

  // 2. Start and then Stop NetworkDeviceImpl; QueueRxSpace after Stop() must also complete
  // immediately with length 0.
  StartNetworkDevice();
  auto stop_result = net_impl_client_.buffer(arena)->Stop();
  ASSERT_OK(stop_result.status());

  fnetdev::wire::RxSpaceBuffer rx_buffer2 = {
      .id = kRxBufferId2,
      .region = {.vmo = kVmoId, .offset = 0, .length = 2048},
  };
  ASSERT_OK(net_impl_client_.buffer(arena)
                ->QueueRxSpace(
                    fidl::VectorView<fnetdev::wire::RxSpaceBuffer>::FromExternal(&rx_buffer2, 1))
                .status());
  ASSERT_OK(rx_completed->Wait(zx::deadline_after(zx::sec(5))));

  driver_test_.RunInEnvironmentTypeContext([&](Environment& env) {
    auto rx = env.fake_ifc_.PopCompleteRx();
    ASSERT_TRUE(rx.has_value());
    ASSERT_EQ(rx->data().size(), 1u);
    EXPECT_EQ(rx->data()[0].id(), kRxBufferId2);
    EXPECT_EQ(rx->data()[0].length(), 0u);
  });
}

// Validates that Inspect tracks online state, throughput metrics, and TX/RX byte counters.
TEST_F(UsbCdcTest, Inspect) {
  StartNetworkDevice();
  ASSERT_NO_FATAL_FAILURE(SetConfiguredAndEnable());

  constexpr uint32_t kTxBufferId = 100;
  constexpr uint8_t kRxBufferId = 201;
  constexpr size_t kTxDataSize = 4;
  constexpr size_t kRxDataSize = 54;

  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(4096, 0, &vmo));
  uint8_t tx_data[] = {0xAA, 0xBB, 0xCC, 0xDD};
  ASSERT_OK(vmo.write(tx_data, 0, sizeof(tx_data)));

  fdf::Arena arena(kArenaTag);
  auto prepare_result = net_impl_client_.buffer(arena)->PrepareVmo(kVmoId, std::move(vmo));
  ASSERT_OK(prepare_result.status());
  ASSERT_OK(prepare_result->s);

  // 1. Queue TX
  fnetdev::wire::BufferRegion tx_region = {.vmo = kVmoId, .offset = 0, .length = kTxDataSize};
  fnetdev::wire::TxBuffer tx_buffer = {
      .id = kTxBufferId,
      .data = fidl::VectorView<fnetdev::wire::BufferRegion>::FromExternal(&tx_region, 1),
  };

  auto tx_completed = std::make_shared<libsync::Completion>();
  driver_test_.RunInEnvironmentTypeContext([tx_completed](Environment& env) {
    env.fake_ifc_.set_on_complete_tx([tx_completed]() { tx_completed->Signal(); });
  });
  ASSERT_OK(net_impl_client_.buffer(arena)
                ->QueueTx(fidl::VectorView<fnetdev::wire::TxBuffer>::FromExternal(&tx_buffer, 1))
                .status());
  driver_test_.RunInDriverContext([](UsbCdcFunction& driver) {});

  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    env.fake_usb_fidl_.fake_endpoint(kBulkInEp).RequestComplete(ZX_OK, kTxDataSize);
  });
  ASSERT_OK(tx_completed->Wait(zx::deadline_after(zx::sec(5))));

  // 2. Queue RX Space and Receive
  auto rx_completed = std::make_shared<libsync::Completion>();
  driver_test_.RunInEnvironmentTypeContext([rx_completed](Environment& env) {
    env.fake_ifc_.set_on_complete_rx([rx_completed]() { rx_completed->Signal(); });
  });

  fnetdev::wire::RxSpaceBuffer rx_space = {
      .id = kRxBufferId,
      .region = {.vmo = kVmoId, .offset = 1024, .length = 2048},
  };
  ASSERT_OK(
      net_impl_client_.buffer(arena)
          ->QueueRxSpace(fidl::VectorView<fnetdev::wire::RxSpaceBuffer>::FromExternal(&rx_space, 1))
          .status());
  driver_test_.RunInDriverContext([](UsbCdcFunction& driver) {});

  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    env.fake_usb_fidl_.fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, kRxDataSize);
  });
  ASSERT_OK(rx_completed->Wait(zx::deadline_after(zx::sec(5))));

  // 3. Trigger throughput and verify
  driver_test_.RunInDriverContext([kTxDataSize, kRxDataSize](UsbCdcFunction& driver) {
    driver.GetThroughputTrackerForTesting().MeasureForTesting(zx::sec(1));

    auto hierarchy = usb_inspect::ReadHierarchyFromInspector(driver.inspector().inspector());

    auto* cdc_node = hierarchy.GetByPath({"usb-cdc-function"});
    ASSERT_NE(cdc_node, nullptr);

    const auto* online_prop = cdc_node->node().get_property<inspect::BoolPropertyValue>("online");
    ASSERT_NE(online_prop, nullptr);
    EXPECT_TRUE(online_prop->value());

    auto* bulk_in = hierarchy.GetByPath({"usb-cdc-function", "bulk_in"});
    ASSERT_NE(bulk_in, nullptr);
    auto err_in = usb_inspect::VerifyEndpointInspect(bulk_in, kTxDataSize, std::nullopt, 0,
                                                     std::nullopt, kTxDataSize);
    EXPECT_TRUE(err_in.is_ok()) << err_in.error_value();

    auto* bulk_out = hierarchy.GetByPath({"usb-cdc-function", "bulk_out"});
    ASSERT_NE(bulk_out, nullptr);
    auto err_out = usb_inspect::VerifyEndpointInspect(
        bulk_out, std::nullopt, kRxDataSize, std::nullopt, UsbCdcFunction::kRxDepth, kRxDataSize);
    EXPECT_TRUE(err_out.is_ok()) << err_out.error_value();
  });
}

// Validates CDC control requests (packet filters, clear halt) and interrupt status notifications.
TEST_F(UsbCdcTest, ControlAndNotifications) {
  ASSERT_NO_FATAL_FAILURE(SetConfiguredAndEnable());

  // 1. Send Class-Interface request to set ethernet packet filter (acknowledged/ZX_OK)
  {
    fuchsia_hardware_usb_descriptor::UsbSetup setup{{
        .bm_request_type = fdescriptor::EndpointDirection::kOut | fdescriptor::RequestType::kClass |
                           fdescriptor::RequestRecipient::kInterface,
        .b_request = fidl::ToUnderlying(fdescriptor::CdcRequest::kSetEthernetPacketFilter),
        .w_value = 0,
        .w_index = 0,
        .w_length = 0,
    }};
    auto result = function_client_->Control({setup, {}});
    ASSERT_TRUE(result.is_ok());
  }

  // 2. Send Standard-Endpoint request to clear halt feature (acknowledged/ZX_OK)
  {
    fuchsia_hardware_usb_descriptor::UsbSetup setup{{
        .bm_request_type = fdescriptor::EndpointDirection::kOut |
                           fdescriptor::RequestType::kStandard |
                           fdescriptor::RequestRecipient::kEndpoint,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature),
        .w_value = fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt),
        .w_index = 0,
        .w_length = 0,
    }};
    auto result = function_client_->Control({setup, {}});
    ASSERT_TRUE(result.is_ok());
  }

  // 3. Send unsupported/invalid request (fails with ZX_ERR_NOT_SUPPORTED)
  {
    fuchsia_hardware_usb_descriptor::UsbSetup setup{{
        .bm_request_type = fdescriptor::EndpointDirection::kOut |
                           fdescriptor::RequestType::kStandard |
                           fdescriptor::RequestRecipient::kDevice,
        .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetAddress),
        .w_value = 5,
        .w_index = 0,
        .w_length = 0,
    }};
    auto result = function_client_->Control({setup, {}});
    ASSERT_TRUE(result.is_error());
    ASSERT_TRUE(result.error_value().is_domain_error());
    ASSERT_EQ(result.error_value().domain_error(), ZX_ERR_NOT_SUPPORTED);
  }

  // 4. Verify Interrupt Notifications are correctly queued on kIntrEp.
  // With coalescing, SetConfigured(true) queues initial notifications (offline, speed = 0).
  // EnablePort(true) sets pending_notification_ = true while initial requests are in flight.
  ASSERT_TRUE(driver_test_.runtime().RunWithTimeoutOrUntil(
      [&]() {
        size_t pending = 0;
        driver_test_.RunInEnvironmentTypeContext([&](Environment& env) {
          pending = env.fake_usb_fidl_.fake_endpoint(kIntrEp).pending_request_count();
        });
        return pending == 2u;
      },
      zx::sec(5)));

  driver_test_.RunInEnvironmentTypeContext([&](Environment& env) {
    auto& fake_ep = env.fake_usb_fidl_.fake_endpoint(kIntrEp);

    // Notification 1: Network Connection (Offline)
    {
      auto data_res = fake_ep.ReadPendingRequestData();
      ASSERT_OK(data_res.status_value());
      ASSERT_GE(data_res->size(), sizeof(usb_cdc_notification_t));
      usb_cdc_notification_t notif;
      std::memcpy(&notif, data_res->data(), sizeof(notif));
      EXPECT_EQ(notif.bmRequestType, fdescriptor::EndpointDirection::kIn |
                                         fdescriptor::RequestType::kClass |
                                         fdescriptor::RequestRecipient::kInterface);
      EXPECT_EQ(notif.bNotification, fdescriptor::CdcNotification::kNetworkConnection);
      EXPECT_EQ(le16toh(notif.wValue), 0);  // Offline
      EXPECT_EQ(le16toh(notif.wLength), 0);
      fake_ep.RequestComplete(ZX_OK, sizeof(usb_cdc_notification_t));
    }

    // Notification 2: Speed Change (Offline / 0 bps)
    {
      auto data_res = fake_ep.ReadPendingRequestData();
      ASSERT_OK(data_res.status_value());
      ASSERT_GE(data_res->size(), sizeof(usb_cdc_speed_change_notification_t));
      usb_cdc_speed_change_notification_t notif;
      std::memcpy(&notif, data_res->data(), sizeof(notif));
      EXPECT_EQ(notif.notification.bmRequestType, fdescriptor::EndpointDirection::kIn |
                                                      fdescriptor::RequestType::kClass |
                                                      fdescriptor::RequestRecipient::kInterface);
      EXPECT_EQ(notif.notification.bNotification,
                fdescriptor::CdcNotification::kConnectionSpeedChange);
      EXPECT_EQ(le16toh(notif.notification.wLength), 2 * sizeof(uint32_t));
      EXPECT_EQ(le32toh(notif.downlink_br), 0u);
      EXPECT_EQ(le32toh(notif.uplink_br), 0u);
      fake_ep.RequestComplete(ZX_OK, sizeof(usb_cdc_speed_change_notification_t));
    }
  });

  // After the first pair completes, the pending online notification pair is dispatched.
  ASSERT_TRUE(driver_test_.runtime().RunWithTimeoutOrUntil(
      [&]() {
        size_t pending = 0;
        driver_test_.RunInEnvironmentTypeContext([&](Environment& env) {
          pending = env.fake_usb_fidl_.fake_endpoint(kIntrEp).pending_request_count();
        });
        return pending == 2u;
      },
      zx::sec(5)));

  driver_test_.RunInEnvironmentTypeContext([&](Environment& env) {
    auto& fake_ep = env.fake_usb_fidl_.fake_endpoint(kIntrEp);

    // Notification 3: Network Connection (Online)
    {
      auto data_res = fake_ep.ReadPendingRequestData();
      ASSERT_OK(data_res.status_value());
      ASSERT_GE(data_res->size(), sizeof(usb_cdc_notification_t));
      usb_cdc_notification_t notif;
      std::memcpy(&notif, data_res->data(), sizeof(notif));
      EXPECT_EQ(notif.bmRequestType, fdescriptor::EndpointDirection::kIn |
                                         fdescriptor::RequestType::kClass |
                                         fdescriptor::RequestRecipient::kInterface);
      EXPECT_EQ(notif.bNotification, fdescriptor::CdcNotification::kNetworkConnection);
      EXPECT_EQ(le16toh(notif.wValue), 1);  // Online
      EXPECT_EQ(le16toh(notif.wLength), 0);
      fake_ep.RequestComplete(ZX_OK, sizeof(usb_cdc_notification_t));
    }

    // Notification 4: Speed Change (Online / 100 Mbps)
    {
      auto data_res = fake_ep.ReadPendingRequestData();
      ASSERT_OK(data_res.status_value());
      ASSERT_GE(data_res->size(), sizeof(usb_cdc_speed_change_notification_t));
      usb_cdc_speed_change_notification_t notif;
      std::memcpy(&notif, data_res->data(), sizeof(notif));
      EXPECT_EQ(notif.notification.bmRequestType, fdescriptor::EndpointDirection::kIn |
                                                      fdescriptor::RequestType::kClass |
                                                      fdescriptor::RequestRecipient::kInterface);
      EXPECT_EQ(notif.notification.bNotification,
                fdescriptor::CdcNotification::kConnectionSpeedChange);
      EXPECT_EQ(le16toh(notif.notification.wLength), 2 * sizeof(uint32_t));
      EXPECT_EQ(le32toh(notif.downlink_br), 100 * 1000 * 1000u);
      EXPECT_EQ(le32toh(notif.uplink_br), 100 * 1000 * 1000u);
      fake_ep.RequestComplete(ZX_OK, sizeof(usb_cdc_speed_change_notification_t));
    }
  });

  // Let the driver process all completions and return requests to its pool.
  ASSERT_TRUE(driver_test_.runtime().RunWithTimeoutOrUntil(
      [&]() {
        bool full = false;
        driver_test_.RunInDriverContext(
            [&](UsbCdcFunction& driver) { full = driver.IntrEpRequestsFull(); });
        return full;
      },
      zx::sec(5)));
}

// Validates that unbind/transport failures on endpoint channels mark the corresponding endpoint
// client dead to prevent subsequent operations. Requires dead-endpoint tracking and error
// callbacks on endpoint clients.
TEST_F(UsbCdcTest, EndpointFailureMarksEndpointDead) {
  StartNetworkDevice();
  ASSERT_NO_FATAL_FAILURE(SetConfiguredAndEnable());

  // Verify the Configure() descriptor payload starts with the CDC Ethernet IAD.
  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    std::vector<uint8_t> config = env.fake_usb_fidl_.configuration();
    ASSERT_GE(config.size(), sizeof(usb_interface_assoc_descriptor_t));
    usb_interface_assoc_descriptor_t iad;
    memcpy(&iad, config.data(), sizeof(iad));
    EXPECT_EQ(iad.b_length, sizeof(usb_interface_assoc_descriptor_t));
    EXPECT_EQ(iad.b_descriptor_type,
              fidl::ToUnderlying(fdescriptor::DescriptorType::kInterfaceAssociation));
    EXPECT_EQ(iad.b_first_interface, kCommInterface);
    EXPECT_EQ(iad.b_interface_count, 2u);
    EXPECT_EQ(iad.b_function_class, fidl::ToUnderlying(fdescriptor::UsbClass::kComm));
    EXPECT_EQ(iad.b_function_sub_class, fidl::ToUnderlying(fdescriptor::CdcSubclass::kEthernet));
    EXPECT_EQ(iad.b_function_protocol, 0u);
  });

  // 1. Prepare a VMO and queue an in-flight TX buffer before closing the endpoints.
  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(4096, 0, &vmo));
  uint8_t data[] = {0xAA, 0xBB, 0xCC, 0xDD};
  ASSERT_OK(vmo.write(data, 0, sizeof(data)));
  fdf::Arena arena(kArenaTag);
  auto prepare_result = net_impl_client_.buffer(arena)->PrepareVmo(kVmoId, std::move(vmo));
  ASSERT_OK(prepare_result.status());
  ASSERT_OK(prepare_result->s);

  constexpr uint32_t kInFlightBufferId = 100;
  fnetdev::wire::BufferRegion region = {
      .vmo = kVmoId,
      .offset = 0,
      .length = sizeof(data),
  };
  fnetdev::wire::TxBuffer in_flight_tx{
      .id = kInFlightBufferId,
      .data = fidl::VectorView<fnetdev::wire::BufferRegion>::FromExternal(&region, 1),
  };
  ASSERT_OK(net_impl_client_.buffer(arena)
                ->QueueTx(fidl::VectorView<fnetdev::wire::TxBuffer>::FromExternal(&in_flight_tx, 1))
                .status());

  ASSERT_TRUE(driver_test_.runtime().RunWithTimeoutOrUntil(
      [&]() {
        size_t pending = 0;
        driver_test_.RunInEnvironmentTypeContext([&](Environment& env) {
          pending = env.fake_usb_fidl_.fake_endpoint(kBulkInEp).pending_request_count();
        });
        return pending == 1;
      },
      zx::duration::infinite()));

  // 2. Close the UsbFunction server endpoint clients on kBulkInEp, kBulkOutEp, and kIntrEp.
  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    env.fake_usb_fidl_.fake_endpoint(kBulkInEp).Close();
    env.fake_usb_fidl_.fake_endpoint(kBulkOutEp).Close();
    env.fake_usb_fidl_.fake_endpoint(kIntrEp).Close();
  });

  // 3. Verify the in-flight TX buffer is immediately discarded with ZX_ERR_PEER_CLOSED on unbind.
  std::optional<fnetdev::wire::TxResult> in_flight_result;
  ASSERT_TRUE(driver_test_.runtime().RunWithTimeoutOrUntil(
      [&]() {
        driver_test_.RunInEnvironmentTypeContext(
            [&](Environment& env) { in_flight_result = env.fake_ifc_.PopCompleteTx(); });
        return in_flight_result.has_value();
      },
      zx::duration::infinite()));
  EXPECT_EQ(in_flight_result->id, kInFlightBufferId);
  EXPECT_EQ(in_flight_result->status, ZX_ERR_PEER_CLOSED);

  // 4. Verify a new QueueTx after unbind also completes with ZX_ERR_PEER_CLOSED.
  constexpr uint32_t kPostUnbindBufferId = 101;
  fnetdev::wire::TxBuffer post_unbind_tx{
      .id = kPostUnbindBufferId,
      .data = fidl::VectorView<fnetdev::wire::BufferRegion>::FromExternal(&region, 1),
  };
  ASSERT_OK(
      net_impl_client_.buffer(arena)
          ->QueueTx(fidl::VectorView<fnetdev::wire::TxBuffer>::FromExternal(&post_unbind_tx, 1))
          .status());

  std::optional<fnetdev::wire::TxResult> post_unbind_result;
  ASSERT_TRUE(driver_test_.runtime().RunWithTimeoutOrUntil(
      [&]() {
        driver_test_.RunInEnvironmentTypeContext(
            [&](Environment& env) { post_unbind_result = env.fake_ifc_.PopCompleteTx(); });
        return post_unbind_result.has_value();
      },
      zx::duration::infinite()));
  EXPECT_EQ(post_unbind_result->id, kPostUnbindBufferId);
  EXPECT_EQ(post_unbind_result->status, ZX_ERR_PEER_CLOSED);

  // 5. Verify SetInterface(alt_setting = 1) fails with ZX_ERR_PEER_CLOSED and keeps the port
  // offline when bulk endpoints have unbound.
  {
    fidl::Result result = function_client_->SetInterface({{
        .interface = kDataInterface,
        .alt_setting = 1,
    }});
    ASSERT_TRUE(result.is_error());
    ASSERT_TRUE(result.error_value().is_domain_error());
    EXPECT_STATUS(result.error_value().domain_error(), ZX_ERR_PEER_CLOSED);
  }
  driver_test_.RunInDriverContext([](UsbCdcFunction& driver) { EXPECT_FALSE(driver.online()); });

  // 6. Deconfigure the driver to verify SetConfigured(false) succeeds without hanging on dead
  // endpoints.
  {
    fidl::Result result = function_client_->SetConfigured({{
        .configured = false,
        .speed = fuchsia_hardware_usb_descriptor::UsbSpeed::kUndefined,
    }});
    ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
  }
}

class UsbCdcNoMetadataTest : public UsbCdcTest {
 protected:
  void ConfigureMetadata(Environment& env) override {
    // Do nothing to simulate metadata not found!
  }
};

// Validates that the driver falls back to generating a random locally-administered MAC address
// when boot metadata is missing.
TEST_F(UsbCdcNoMetadataTest, FallbackToRandomMacAddress) {
  // The driver should successfully start and generate a random MAC address.
  // We can verify that the generated MAC address has the local-assignment bit (0x02) set
  // and the multicast bit (0x01) cleared!
  driver_test_.RunInDriverContext([](UsbCdcFunction& driver) {
    std::array<uint8_t, 6> mac = driver.mac_addr();
    EXPECT_EQ(mac[0] & 0x03, 0x02);
  });
}

class UsbCdcInvalidMetadataTest : public UsbCdcTest {
 protected:
  void ConfigureMetadata(Environment& env) override {
    expect_start_success_ = false;
    // Set invalid metadata that is missing the mac_address field.
    fuchsia_boot_metadata::MacAddressMetadata metadata;
    env.mac_address_ = metadata;
  }
};

// Validates that driver startup fails cleanly when corrupted or incomplete MAC metadata is
// provided.
TEST_F(UsbCdcInvalidMetadataTest, FailsToStart) {
  // Driver fails to start in SetUp() because expect_start_success_ is false and
  // StartDriver() returns a failure, which is verified by SetUp().
}

TEST_F(UsbCdcTest, RapidInterfaceTogglesDoNotExhaustInterruptRequests) {
  StartNetworkDevice();

  // SetConfigured(true) queues the initial notification pair (network + speed).
  {
    fidl::Result result = function_client_->SetConfigured({{
        .configured = true,
        .speed = fuchsia_hardware_usb_descriptor::UsbSpeed::kHigh,
    }});
    ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
  }

  // Verify initial in-flight count is 2 and 2 requests are pending in fake endpoint.
  ASSERT_TRUE(driver_test_.runtime().RunWithTimeoutOrUntil(
      [&]() {
        bool ready = false;
        driver_test_.RunInEnvironmentTypeContext([&ready](Environment& env) {
          ready = (env.fake_usb_fidl_.fake_endpoint(kIntrEp).pending_request_count() == 2);
        });
        return ready;
      },
      zx::sec(5)));

  // Rapidly toggle interface 10 times without completing any interrupt requests on kIntrEp.
  // This simulates Pontis / WebUSB host behavior where endpoint 0x81 is never polled.
  for (int i = 0; i < 10; ++i) {
    {
      fidl::Result result = function_client_->SetInterface({{
          .interface = kDataInterface,
          .alt_setting = 1,
      }});
      ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
    }
    {
      fidl::Result result = function_client_->SetInterface({{
          .interface = kDataInterface,
          .alt_setting = 0,
      }});
      ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
    }
  }

  // Verify that intr_ep_ in_flight never exceeded 2 and the online Inspect property reflects the
  // final interface state (false).
  driver_test_.RunInDriverContext([](UsbCdcFunction& driver) {
    auto hierarchy = usb_inspect::ReadHierarchyFromInspector(driver.inspector().inspector());
    auto* cdc_node = hierarchy.GetByPath({"usb-cdc-function"});
    ASSERT_TRUE(cdc_node != nullptr);

    const auto* online_prop = cdc_node->node().get_property<inspect::BoolPropertyValue>("online");
    ASSERT_TRUE(online_prop != nullptr);
    EXPECT_FALSE(online_prop->value());
  });

  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kIntrEp).pending_request_count(), 2u);
  });

  // One more toggle to alt_setting 1 to verify online property transitions to true.
  {
    fidl::Result result = function_client_->SetInterface({{
        .interface = kDataInterface,
        .alt_setting = 1,
    }});
    ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
  }

  driver_test_.RunInDriverContext([](UsbCdcFunction& driver) {
    auto hierarchy = usb_inspect::ReadHierarchyFromInspector(driver.inspector().inspector());
    auto* cdc_node = hierarchy.GetByPath({"usb-cdc-function"});
    ASSERT_TRUE(cdc_node != nullptr);

    const auto* online_prop = cdc_node->node().get_property<inspect::BoolPropertyValue>("online");
    ASSERT_TRUE(online_prop != nullptr);
    EXPECT_TRUE(online_prop->value());
  });
}

TEST_F(UsbCdcTest, PendingNotificationDispatchedOnCompletion) {
  StartNetworkDevice();

  // SetConfigured(true) queues initial notifications with online = false.
  {
    fidl::Result result = function_client_->SetConfigured({{
        .configured = true,
        .speed = fuchsia_hardware_usb_descriptor::UsbSpeed::kHigh,
    }});
    ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
  }

  // Wait for initial notification pair to arrive at fake endpoint.
  ASSERT_TRUE(driver_test_.runtime().RunWithTimeoutOrUntil(
      [&]() {
        bool ready = false;
        driver_test_.RunInEnvironmentTypeContext([&ready](Environment& env) {
          ready = (env.fake_usb_fidl_.fake_endpoint(kIntrEp).pending_request_count() == 2);
        });
        return ready;
      },
      zx::sec(5)));

  // Verify initial in-flight request has network_notification wValue = 0 (offline).
  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    ASSERT_EQ(env.fake_usb_fidl_.fake_endpoint(kIntrEp).pending_request_count(), 2u);
    auto data = env.fake_usb_fidl_.fake_endpoint(kIntrEp).ReadPendingRequestData();
    ASSERT_TRUE(data.is_ok());
    ASSERT_GE(data->size(), sizeof(usb_cdc_notification_t));
    const auto* notif = reinterpret_cast<const usb_cdc_notification_t*>(data->data());
    EXPECT_EQ(notif->bNotification, fdescriptor::CdcNotification::kNetworkConnection);
    EXPECT_EQ(notif->wValue, 0u);
  });

  // Toggle interface to alt_setting 1 while initial notification is in flight.
  // This should set pending_notification_ = true without queueing additional requests.
  {
    fidl::Result result = function_client_->SetInterface({{
        .interface = kDataInterface,
        .alt_setting = 1,
    }});
    ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
  }

  // Pending request count in fake endpoint should still be 2 (no extra requests queued).
  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kIntrEp).pending_request_count(), 2u);
  });

  // Complete the first in-flight request on fake_endpoint(kIntrEp).
  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    env.fake_usb_fidl_.fake_endpoint(kIntrEp).RequestComplete(ZX_OK,
                                                              sizeof(usb_cdc_notification_t));
  });

  // Wait for the first completion to be processed by the driver.
  ASSERT_TRUE(driver_test_.runtime().RunWithTimeoutOrUntil(
      [&]() {
        bool ready = false;
        driver_test_.RunInDriverContext([&ready](UsbCdcFunction& driver) {
          ready = (driver.GetInFlightInterruptCountForTesting() == 1u);
        });
        return ready;
      },
      zx::sec(5)));

  // With only 1 request completed, in_flight should be 1 and pending notification should NOT
  // have been dispatched yet.
  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kIntrEp).pending_request_count(), 1u);
  });

  // Now complete the second in-flight request.
  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    env.fake_usb_fidl_.fake_endpoint(kIntrEp).RequestComplete(
        ZX_OK, sizeof(usb_cdc_speed_change_notification_t));
  });

  // Wait deterministically for CdcIntrComplete to return requests and re-dispatch
  // the pending notification pair (which will queue 2 new requests to kIntrEp).
  ASSERT_TRUE(driver_test_.runtime().RunWithTimeoutOrUntil(
      [&]() {
        bool ready = false;
        driver_test_.RunInEnvironmentTypeContext([&ready](Environment& env) {
          ready = (env.fake_usb_fidl_.fake_endpoint(kIntrEp).pending_request_count() == 2);
        });
        return ready;
      },
      zx::sec(5)));

  // Wait for driver to have both new requests marked in-flight.
  ASSERT_TRUE(driver_test_.runtime().RunWithTimeoutOrUntil(
      [&]() {
        bool ready = false;
        driver_test_.RunInDriverContext([&ready](UsbCdcFunction& driver) {
          ready = (driver.GetInFlightInterruptCountForTesting() == 2u);
        });
        return ready;
      },
      zx::sec(5)));

  // Verify that the newly dispatched notification has updated status (wValue = 1, online).
  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    auto data = env.fake_usb_fidl_.fake_endpoint(kIntrEp).ReadPendingRequestData();
    ASSERT_TRUE(data.is_ok());
    ASSERT_GE(data->size(), sizeof(usb_cdc_notification_t));
    const auto* notif = reinterpret_cast<const usb_cdc_notification_t*>(data->data());
    EXPECT_EQ(notif->bNotification, fdescriptor::CdcNotification::kNetworkConnection);
    EXPECT_EQ(notif->wValue, 1u);
  });
}

TEST_F(UsbCdcTest, SetConfiguredFalseClearsPendingNotification) {
  StartNetworkDevice();

  // SetConfigured(true) queues initial notification pair.
  {
    fidl::Result result = function_client_->SetConfigured({{
        .configured = true,
        .speed = fuchsia_hardware_usb_descriptor::UsbSpeed::kHigh,
    }});
    ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
  }

  // Toggle interface to alt_setting 1 to set pending_notification_ = true.
  {
    fidl::Result result = function_client_->SetInterface({{
        .interface = kDataInterface,
        .alt_setting = 1,
    }});
    ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
  }

  // Deconfigure device: SetConfigured(false).
  // This should reset pending_notification_ = false and disable endpoints.
  {
    fidl::Result result = function_client_->SetConfigured({{
        .configured = false,
        .speed = fuchsia_hardware_usb_descriptor::UsbSpeed::kUndefined,
    }});
    ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
  }

  // Wait for cancelled requests to complete and return to intr_ep_.
  ASSERT_TRUE(driver_test_.runtime().RunWithTimeoutOrUntil(
      [&]() {
        bool ready = false;
        driver_test_.RunInDriverContext([&ready](UsbCdcFunction& driver) {
          ready = (driver.GetInFlightInterruptCountForTesting() == 0u);
        });
        return ready;
      },
      zx::sec(5)));

  // Verify that all requests have been returned to intr_ep_ (0 in flight)
  // and no new requests were dispatched after deconfiguration.
  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kIntrEp).pending_request_count(), 0u);
  });
}
// Validates that speed_notification in CdcSendNotifications correctly clears request buffers
// before CachedCopyTo. When interrupt requests are recycled through CancelAll or out-of-order
// completions, a request that previously held an 8-byte network_notification may be assigned
// to speed_notification (which requires 16 bytes). Without clear_buffers(), CachedCopyTo
// caps the write at 8 bytes, causing an incomplete copy error.
TEST_F(UsbCdcTest, SpeedNotificationCopiesSuccessfullyWhenRequestRecycled) {
  StartNetworkDevice();

  // Configure first to allocate interrupt requests and drain the initial two notifications.
  fidl::Result init_result = function_client_->SetConfigured({{
      .configured = true,
      .speed = fuchsia_hardware_usb_descriptor::UsbSpeed::kHigh,
  }});
  ASSERT_TRUE(init_result.is_ok()) << init_result.error_value().FormatDescription();

  ASSERT_TRUE(driver_test_.runtime().RunWithTimeoutOrUntil(
      [&]() {
        bool ready = false;
        driver_test_.RunInEnvironmentTypeContext([&ready](Environment& env) {
          ready = (env.fake_usb_fidl_.fake_endpoint(kIntrEp).pending_request_count() == 2);
        });
        return ready;
      },
      zx::duration::infinite()));
  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    auto& fake_ep = env.fake_usb_fidl_.fake_endpoint(kIntrEp);
    fake_ep.RequestComplete(ZX_OK, sizeof(usb_cdc_notification_t));
    fake_ep.RequestComplete(ZX_OK, sizeof(usb_cdc_speed_change_notification_t));
  });
  ASSERT_TRUE(driver_test_.runtime().RunWithTimeoutOrUntil(
      [&]() {
        bool ready = false;
        driver_test_.RunInDriverContext([&ready](UsbCdcFunction& driver) {
          ready = (driver.GetInFlightInterruptCountForTesting() == 0u);
        });
        return ready;
      },
      zx::duration::infinite()));

  // Prepare requests in intr_ep_ with a stale size of 8 (simulating recycling requests
  // previously used for network_notification).
  driver_test_.RunInDriverContext([](UsbCdcFunction& driver) {
    UsbCdcTestHelper::PrepareRecycledInterruptRequestsForTesting(driver);
  });

  // Soft-reset SetConfigured(true) calls CdcSendNotifications(), which pops:
  // - req (network_notification) which resets size to 0 via req->clear_buffers()
  // - req2 (speed_notification) which resets size to 0 via req2->clear_buffers()
  fidl::Result result = function_client_->SetConfigured({{
      .configured = true,
      .speed = fuchsia_hardware_usb_descriptor::UsbSpeed::kHigh,
  }});
  ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();

  // Verify that CdcSendNotifications succeeded in copying the full 16 bytes and queued
  // both notifications to the endpoint.
  // Without req2->clear_buffers(), CachedCopyTo only copies 8 bytes and drops the notifications.
  ASSERT_TRUE(driver_test_.runtime().RunWithTimeoutOrUntil(
      [&]() {
        bool ready = false;
        driver_test_.RunInEnvironmentTypeContext([&ready](Environment& env) {
          ready = (env.fake_usb_fidl_.fake_endpoint(kIntrEp).pending_request_count() == 2);
        });
        return ready;
      },
      zx::sec(5)));

  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    auto& fake_ep = env.fake_usb_fidl_.fake_endpoint(kIntrEp);
    ASSERT_EQ(fake_ep.pending_request_count(), 2u);

    // Read and complete first request (network_notification, 8 bytes).
    auto net_data = fake_ep.ReadPendingRequestData();
    ASSERT_OK(net_data.status_value());
    ASSERT_EQ(net_data->size(), sizeof(usb_cdc_notification_t));
    usb_cdc_notification_t net_notif;
    std::memcpy(&net_notif, net_data->data(), sizeof(net_notif));
    EXPECT_EQ(net_notif.bmRequestType, kClassInterfaceIn);
    EXPECT_EQ(net_notif.bNotification,
              fidl::ToUnderlying(fdescriptor::CdcNotification::kNetworkConnection));
    EXPECT_EQ(le16toh(net_notif.wValue), 0u);
    EXPECT_EQ(le16toh(net_notif.wIndex), kDataInterface);
    EXPECT_EQ(le16toh(net_notif.wLength), 0u);
    fake_ep.RequestComplete(ZX_OK, sizeof(usb_cdc_notification_t));

    // Read and complete second request (speed_notification, 16 bytes).
    auto speed_data = fake_ep.ReadPendingRequestData();
    ASSERT_OK(speed_data.status_value());
    ASSERT_EQ(speed_data->size(), sizeof(usb_cdc_speed_change_notification_t));
    usb_cdc_speed_change_notification_t notif;
    std::memcpy(&notif, speed_data->data(), sizeof(notif));
    EXPECT_EQ(notif.notification.bmRequestType, kClassInterfaceIn);
    EXPECT_EQ(notif.notification.bNotification,
              fidl::ToUnderlying(fdescriptor::CdcNotification::kConnectionSpeedChange));
    EXPECT_EQ(le16toh(notif.notification.wValue), 0u);
    EXPECT_EQ(le16toh(notif.notification.wIndex), kDataInterface);
    EXPECT_EQ(le16toh(notif.notification.wLength), 2 * sizeof(uint32_t));
    EXPECT_EQ(le32toh(notif.downlink_br), 0u);
    EXPECT_EQ(le32toh(notif.uplink_br), 0u);
    fake_ep.RequestComplete(ZX_OK, sizeof(usb_cdc_speed_change_notification_t));
  });

  // Verify that both completed requests returned to intr_ep_ and 0 remain in flight.
  ASSERT_TRUE(driver_test_.runtime().RunWithTimeoutOrUntil(
      [&]() {
        bool ready = false;
        driver_test_.RunInDriverContext([&ready](UsbCdcFunction& driver) {
          ready = (driver.GetInFlightInterruptCountForTesting() == 0u);
        });
        return ready;
      },
      zx::sec(5)));
}

// Validates that when NetworkDeviceImpl::Stop() discards pending TX buffers while a USB TX request
// is still in flight on bulk_in_ep_, the subsequent USB completion for that discarded TX request is
// cleanly consumed without logging an unexpected TX completion error or corrupting later QueueTx
// buffer IDs.
TEST_F(UsbCdcTest, StopWithInFlightTxConsumesSubsequentUsbCompletionWithoutError) {
  StartNetworkDevice();
  ASSERT_NO_FATAL_FAILURE(SetConfiguredAndEnable());

  constexpr uint32_t kBufferId1 = 101;
  constexpr uint32_t kBufferId2 = 102;

  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(4096, 0, &vmo));
  uint8_t data[] = {0xAA, 0xBB, 0xCC, 0xDD};
  ASSERT_OK(vmo.write(data, 0, sizeof(data)));
  fdf::Arena arena(kArenaTag);
  auto prepare_result = net_impl_client_.buffer(arena)->PrepareVmo(kVmoId, std::move(vmo));
  ASSERT_OK(prepare_result.status());
  ASSERT_OK(prepare_result->s);

  // 1. Queue first TX buffer and stop netdevice while the USB request is still in flight on
  // kBulkInEp. Stop() calls DiscardPendingTxBuffers(ZX_ERR_CANCELED), returning kBufferId1 early.
  auto stop_netdevice = [&]() {
    auto stop_res = net_impl_client_.buffer(arena)->Stop();
    ASSERT_OK(stop_res.status());
  };
  ASSERT_NO_FATAL_FAILURE(
      ExecuteMockNetworkTransaction(kBufferId1, sizeof(data), ZX_ERR_CANCELED, stop_netdevice));

  // 2. Restart netdevice and queue a second TX buffer (kBufferId2) while the first USB request from
  // kBufferId1 is still in flight on kBulkInEp.
  StartNetworkDevice();
  auto complete_both_usb_requests = [&]() {
    driver_test_.RunInEnvironmentTypeContext([&](Environment& env) {
      // First completion corresponds to the discarded kBufferId1 request; it must be consumed
      // silently without popping kBufferId2 from tx_completion_queue_.
      env.fake_usb_fidl_.fake_endpoint(kBulkInEp).RequestComplete(ZX_ERR_CANCELED, 0);
      // Second completion corresponds to kBufferId2 and must complete with ZX_OK.
      env.fake_usb_fidl_.fake_endpoint(kBulkInEp).RequestComplete(ZX_OK, sizeof(data));
    });
  };
  ASSERT_NO_FATAL_FAILURE(
      ExecuteMockNetworkTransaction(kBufferId2, sizeof(data), ZX_OK, complete_both_usb_requests));
}

TEST_F(UsbCdcTest, VmosRegisteredOnlyWhileConfiguredAndDataActive) {
  StartNetworkDevice();

  // Before SetConfigured(true): 0 VMOs registered on all endpoints.
  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kIntrEp).registered_vmo_count(), 0u);
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kBulkInEp).registered_vmo_count(), 0u);
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kBulkOutEp).registered_vmo_count(), 0u);
  });

  // SetConfigured(true) registers only interrupt endpoint VMOs; bulk stays 0 while alt=0.
  fidl::Result cfg = function_client_->SetConfigured({{
      .configured = true,
      .speed = fdescriptor::UsbSpeed::kHigh,
  }});
  ASSERT_TRUE(cfg.is_ok()) << cfg.error_value().FormatDescription();
  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kIntrEp).registered_vmo_count(),
              static_cast<size_t>(INTR_COUNT));
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kBulkInEp).registered_vmo_count(), 0u);
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kBulkOutEp).registered_vmo_count(), 0u);
  });

  // SetInterface(data, alt=1) registers bulk IN and bulk OUT VMOs.
  fidl::Result iface_on = function_client_->SetInterface({{
      .interface = kDataInterface,
      .alt_setting = 1,
  }});
  ASSERT_TRUE(iface_on.is_ok()) << iface_on.error_value().FormatDescription();
  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kIntrEp).registered_vmo_count(),
              static_cast<size_t>(INTR_COUNT));
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kBulkInEp).registered_vmo_count(),
              UsbCdcFunction::kTxDepth);
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kBulkOutEp).registered_vmo_count(),
              UsbCdcFunction::kRxDepth);
  });

  // SetInterface(data, alt=0) unregisters bulk VMOs while keeping interrupt VMOs registered.
  fidl::Result iface_off = function_client_->SetInterface({{
      .interface = kDataInterface,
      .alt_setting = 0,
  }});
  ASSERT_TRUE(iface_off.is_ok()) << iface_off.error_value().FormatDescription();
  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kIntrEp).registered_vmo_count(),
              static_cast<size_t>(INTR_COUNT));
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kBulkInEp).registered_vmo_count(), 0u);
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kBulkOutEp).registered_vmo_count(), 0u);
  });

  // Re-enable alt=1, then soft reset SetConfigured(true -> true): bulk VMOs are unpinned.
  iface_on = function_client_->SetInterface({{
      .interface = kDataInterface,
      .alt_setting = 1,
  }});
  ASSERT_TRUE(iface_on.is_ok()) << iface_on.error_value().FormatDescription();
  cfg = function_client_->SetConfigured({{
      .configured = true,
      .speed = fdescriptor::UsbSpeed::kHigh,
  }});
  ASSERT_TRUE(cfg.is_ok()) << cfg.error_value().FormatDescription();
  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kIntrEp).registered_vmo_count(),
              static_cast<size_t>(INTR_COUNT));
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kBulkInEp).registered_vmo_count(), 0u);
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kBulkOutEp).registered_vmo_count(), 0u);
  });

  // SetConfigured(false) unregisters all VMOs (including interrupt).
  fidl::Result uncfg = function_client_->SetConfigured({{
      .configured = false,
      .speed = fdescriptor::UsbSpeed::kUndefined,
  }});
  ASSERT_TRUE(uncfg.is_ok()) << uncfg.error_value().FormatDescription();
  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kIntrEp).registered_vmo_count(), 0u);
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kBulkInEp).registered_vmo_count(), 0u);
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kBulkOutEp).registered_vmo_count(), 0u);
  });

  // Re-configuring and enabling data interface works end-to-end.
  ASSERT_NO_FATAL_FAILURE(SetConfiguredAndEnable());
  constexpr uint32_t kBufferId = 301;
  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(4096, 0, &vmo));
  uint8_t data[] = {0x11, 0x22, 0x33, 0x44};
  ASSERT_OK(vmo.write(data, 0, sizeof(data)));
  fdf::Arena arena(kArenaTag);
  auto prepare_result = net_impl_client_.buffer(arena)->PrepareVmo(kVmoId, std::move(vmo));
  ASSERT_OK(prepare_result.status());
  ASSERT_OK(prepare_result->s);
  ASSERT_NO_FATAL_FAILURE(ExecuteMockNetworkTransaction(kBufferId, sizeof(data), ZX_OK, [&]() {
    driver_test_.RunInEnvironmentTypeContext([&](Environment& env) {
      env.fake_usb_fidl_.fake_endpoint(kBulkInEp).RequestComplete(ZX_OK, sizeof(data));
    });
  }));

  // Also exercise one RX completion after reconnecting.
  constexpr uint32_t kRxBufferId = 302;
  auto rx_completed = std::make_shared<libsync::Completion>();
  driver_test_.RunInEnvironmentTypeContext([&](Environment& env) {
    env.fake_ifc_.set_on_complete_rx([rx_completed]() { rx_completed->Signal(); });
  });
  fnetdev::wire::RxSpaceBuffer rx_space{
      .id = kRxBufferId,
      .region = {.vmo = kVmoId, .offset = 64, .length = 256},
  };
  ASSERT_OK(
      net_impl_client_.buffer(arena)
          ->QueueRxSpace(fidl::VectorView<fnetdev::wire::RxSpaceBuffer>::FromExternal(&rx_space, 1))
          .status());
  driver_test_.RunInDriverContext([](UsbCdcFunction&) {});
  driver_test_.RunInEnvironmentTypeContext([&](Environment& env) {
    env.fake_usb_fidl_.fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, sizeof(data));
  });
  ASSERT_OK(rx_completed->Wait(zx::time::infinite()));
  driver_test_.RunInEnvironmentTypeContext([&](Environment& env) {
    auto rx_buf = env.fake_ifc_.PopCompleteRx();
    ASSERT_TRUE(rx_buf.has_value());
    ASSERT_EQ(rx_buf->data().size(), 1u);
    EXPECT_EQ(rx_buf->data()[0].id(), kRxBufferId);
    EXPECT_EQ(rx_buf->data()[0].length(), sizeof(data));
  });

  // Direct StopDriver() while configured and data-active must unpin all three endpoints.
  ASSERT_OK(driver_test_.StopDriver().status_value());
  driver_stopped_ = true;
  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kIntrEp).registered_vmo_count(), 0u);
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kBulkInEp).registered_vmo_count(), 0u);
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kBulkOutEp).registered_vmo_count(), 0u);
  });
}

TEST_F(UsbCdcTest, AddRequestsRollbackAndPartialAllocation) {
  StartNetworkDevice();

  // 1. SetConfigured(true) rolls back if intr_ep_ allocates fewer than 2 requests.
  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    env.fake_usb_fidl_.fake_endpoint(kIntrEp).set_register_vmo_limit(1);
  });
  fidl::Result cfg = function_client_->SetConfigured({{
      .configured = true,
      .speed = fdescriptor::UsbSpeed::kHigh,
  }});
  ASSERT_TRUE(cfg.is_error());
  ASSERT_TRUE(cfg.error_value().is_domain_error());
  EXPECT_EQ(cfg.error_value().domain_error(), ZX_ERR_NO_MEMORY);
  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kIntrEp).registered_vmo_count(), 0u);
    // Partial allocation >= 2 succeeds under memory pressure.
    env.fake_usb_fidl_.fake_endpoint(kIntrEp).set_register_vmo_limit(3);
  });

  cfg = function_client_->SetConfigured({{
      .configured = true,
      .speed = fdescriptor::UsbSpeed::kHigh,
  }});
  ASSERT_TRUE(cfg.is_ok()) << cfg.error_value().FormatDescription();
  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kIntrEp).registered_vmo_count(), 3u);
    env.fake_usb_fidl_.fake_endpoint(kIntrEp).set_register_vmo_limit(std::nullopt);
  });

  // 2. SetInterface(alt=1) rolls back both bulk endpoints if bulk_in_ep_ allocates 0 requests.
  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    env.fake_usb_fidl_.fake_endpoint(kBulkOutEp).set_register_vmo_limit(4);
    env.fake_usb_fidl_.fake_endpoint(kBulkInEp).set_register_vmo_limit(0);
  });
  fidl::Result iface = function_client_->SetInterface({{
      .interface = kDataInterface,
      .alt_setting = 1,
  }});
  ASSERT_TRUE(iface.is_error());
  ASSERT_TRUE(iface.error_value().is_domain_error());
  EXPECT_EQ(iface.error_value().domain_error(), ZX_ERR_NO_MEMORY);
  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kBulkOutEp).registered_vmo_count(), 0u);
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kBulkInEp).registered_vmo_count(), 0u);
    // Partial bulk allocation (> 0 on both endpoints) succeeds and queues available RX requests.
    env.fake_usb_fidl_.fake_endpoint(kBulkInEp).set_register_vmo_limit(4);
  });

  iface = function_client_->SetInterface({{
      .interface = kDataInterface,
      .alt_setting = 1,
  }});
  ASSERT_TRUE(iface.is_ok()) << iface.error_value().FormatDescription();
  ASSERT_TRUE(driver_test_.runtime().RunWithTimeoutOrUntil(
      [&]() {
        bool ready = false;
        driver_test_.RunInEnvironmentTypeContext([&ready](Environment& env) {
          ready = (env.fake_usb_fidl_.fake_endpoint(kBulkOutEp).pending_request_count() == 4u);
        });
        return ready;
      },
      zx::duration::infinite()));
  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kBulkOutEp).registered_vmo_count(), 4u);
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kBulkInEp).registered_vmo_count(), 4u);
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kBulkOutEp).pending_request_count(), 4u);
    env.fake_usb_fidl_.fake_endpoint(kBulkOutEp).set_register_vmo_limit(std::nullopt);
    env.fake_usb_fidl_.fake_endpoint(kBulkInEp).set_register_vmo_limit(std::nullopt);
  });

  // 3. Soft-reset ConfigureEndpoint(intr) failure must unpin intr_ep_ VMOs.
  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    env.fake_usb_fidl_.SetConfigureEndpointStatus(kIntrEp, ZX_ERR_INTERNAL);
  });
  cfg = function_client_->SetConfigured({{
      .configured = true,
      .speed = fdescriptor::UsbSpeed::kHigh,
  }});
  ASSERT_TRUE(cfg.is_error());
  driver_test_.RunInEnvironmentTypeContext([](Environment& env) {
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kIntrEp).registered_vmo_count(), 0u);
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kBulkOutEp).registered_vmo_count(), 0u);
    EXPECT_EQ(env.fake_usb_fidl_.fake_endpoint(kBulkInEp).registered_vmo_count(), 0u);
    env.fake_usb_fidl_.SetConfigureEndpointStatus(kIntrEp, ZX_OK);
  });
}

}  // namespace
}  // namespace usb_cdc_function
