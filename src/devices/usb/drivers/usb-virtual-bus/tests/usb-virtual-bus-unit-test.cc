// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.hardware.usb.dci/cpp/test_base.h>
#include <fidl/fuchsia.hardware.usb.hci/cpp/test_base.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/sync/completion.h>
#include <lib/zx/pager.h>
#include <lib/zx/port.h>

#include <limits>

#include <gtest/gtest.h>

#include "src/devices/usb/drivers/usb-virtual-bus/usb-virtual-bus.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace usb_virtual_bus {
namespace {

namespace fdci = fuchsia_hardware_usb_dci;
namespace fhci = fuchsia_hardware_usb_hci;
namespace fendpoint = fuchsia_hardware_usb_endpoint;
namespace frequest = fuchsia_hardware_usb_request;

const size_t kMaxPacketSize = 16;

class FakeUsbBus : public fidl::testing::TestBase<fhci::UsbHciInterface> {
 public:
  void Bind(fidl::ServerEnd<fhci::UsbHciInterface> server_end) {
    bindings_.AddBinding(fdf::Dispatcher::GetCurrent()->async_dispatcher(), std::move(server_end),
                         this, fidl::kIgnoreBindingClosure);
  }

  void set_remove_device_status(zx_status_t status) { remove_device_status_ = status; }
  void set_add_device_status(zx_status_t status) { add_device_status_ = status; }

  void set_stall_add_device(bool stall) { stall_add_device_ = stall; }
  void signal_add_device() {
    if (saved_add_device_completer_) {
      saved_add_device_completer_->Reply(zx::make_result(add_device_status_));
      saved_add_device_completer_.reset();
    }
  }

  void set_stall_remove_device(bool stall) { stall_remove_device_ = stall; }
  void signal_remove_device() {
    if (saved_remove_device_completer_) {
      saved_remove_device_completer_->Reply(zx::make_result(remove_device_status_));
      saved_remove_device_completer_.reset();
    }
  }

  void AddDevice(AddDeviceRequest& request, AddDeviceCompleter::Sync& completer) override {
    ++add_device_count_;
    if (stall_add_device_) {
      saved_add_device_completer_ = completer.ToAsync();
      return;
    }
    completer.Reply(zx::make_result(add_device_status_));
  }
  void RemoveDevice(RemoveDeviceRequest& request, RemoveDeviceCompleter::Sync& completer) override {
    ++remove_device_count_;
    if (stall_remove_device_) {
      saved_remove_device_completer_ = completer.ToAsync();
      return;
    }
    completer.Reply(zx::make_result(remove_device_status_));
  }
  void ResetPort(ResetPortRequest& request, ResetPortCompleter::Sync& completer) override {
    completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
  }
  void ReinitializeDevice(ReinitializeDeviceRequest& request,
                          ReinitializeDeviceCompleter::Sync& completer) override {
    completer.Reply(zx::error(ZX_ERR_NOT_SUPPORTED));
  }

  bool has_saved_add_device_completer() const { return saved_add_device_completer_.has_value(); }
  bool has_saved_remove_device_completer() const {
    return saved_remove_device_completer_.has_value();
  }
  size_t add_device_count() const { return add_device_count_; }
  size_t remove_device_count() const { return remove_device_count_; }

  void NotImplemented_(const std::string& name, ::fidl::CompleterBase& completer) override {}

 private:
  fidl::ServerBindingGroup<fhci::UsbHciInterface> bindings_;
  zx_status_t remove_device_status_ = ZX_OK;
  zx_status_t add_device_status_ = ZX_OK;
  bool stall_add_device_ = false;
  std::optional<AddDeviceCompleter::Async> saved_add_device_completer_;
  bool stall_remove_device_ = false;
  std::optional<RemoveDeviceCompleter::Async> saved_remove_device_completer_;
  size_t add_device_count_ = 0;
  size_t remove_device_count_ = 0;
};

class EndpointHandler : public fidl::SyncEventHandler<fendpoint::Endpoint> {
 public:
  ~EndpointHandler() { EXPECT_TRUE(expected_on_completion_.empty()); }

  using ExpectedOnCompletionFnType =
      std::function<void(fidl::Event<fendpoint::Endpoint::OnCompletion>& event)>;

  void OnCompletion(fidl::Event<fendpoint::Endpoint::OnCompletion>& event) override {
    ASSERT_FALSE(expected_on_completion_.empty());
    expected_on_completion_.front()(event);
    expected_on_completion_.pop();
  }

  void ExpectOnCompletion(ExpectedOnCompletionFnType fn) {
    expected_on_completion_.emplace(std::move(fn));
  }

  static ExpectedOnCompletionFnType ExpectOnCompletionVmo(size_t data_size,
                                                          uint8_t* data_ptr = nullptr) {
    return [data_size, data_ptr](fidl::Event<fendpoint::Endpoint::OnCompletion>& event) {
      ASSERT_EQ(event.completion().size(), 1UL);
      ASSERT_EQ(event.completion()[0].status(), ZX_OK);
      ASSERT_EQ(event.completion()[0].transfer_size(), data_size);
      if (data_ptr) {
        const auto& data = *event.completion()[0].request()->data();
        ASSERT_EQ(data.size(), 1UL);
        ASSERT_EQ(data[0].offset(), 0UL);
        ASSERT_EQ(data[0].vmo_id().value(), 1UL);
        for (size_t i = 0; i < data_size; i++) {
          ASSERT_EQ(data_ptr[i], static_cast<uint8_t>(i));
        }
      }
    };
  }

 private:
  std::queue<ExpectedOnCompletionFnType> expected_on_completion_;
};

class FakeDci : public fidl::testing::TestBase<fdci::UsbDciInterface> {
 public:
  ~FakeDci() { EXPECT_EQ(expected_control_, 0UL); }

  // FakeEndpoint& endpoint() { return endpoint_; }
  // void WaitForUnbind() { sync_completion_wait(&unbind_sync_, ZX_TIME_INFINITE); }
  fidl::ClientEnd<fdci::UsbDciInterface> Connect() {
    auto [client_end, server_end] = fidl::Endpoints<fdci::UsbDciInterface>::Create();
    bindings_.AddBinding(fdf::Dispatcher::GetCurrent()->async_dispatcher(), std::move(server_end),
                         this, fidl::kIgnoreBindingClosure);
    return std::move(client_end);
  }

  void ExpectControl() { expected_control_++; }
  libsync::Completion& wait_for_control() { return wait_for_control_; }
  std::vector<uint8_t> last_control_write() const { return last_control_write_; }

  void ReplyStoredControl(std::vector<uint8_t> data) {
    ASSERT_TRUE(store_completer_.has_value());
    auto completer = std::move(*store_completer_);
    store_completer_.reset();
    completer.Reply(zx::ok(std::move(data)));
  }

  void set_set_connected_status(zx_status_t status) { set_connected_status_ = status; }
  void set_stall_set_connected(bool stall) { stall_set_connected_ = stall; }
  bool has_saved_set_connected_completer() const { return set_connected_completer_.has_value(); }
  void signal_set_connected() {
    if (set_connected_completer_) {
      if (set_connected_status_ == ZX_OK) {
        connected_ = pending_connected_value_;
      }
      set_connected_completer_->Reply(zx::make_result(set_connected_status_));
      set_connected_completer_.reset();
    }
  }

  void Control(ControlRequest& request, ControlCompleter::Sync& completer) override {
    if (!expected_control_) {
      // Used for Disconnect and unbind tests. Store the completer.
      store_completer_.emplace(completer.ToAsync());
      wait_for_control_.Signal();
      return;
    }
    expected_control_--;

    last_control_write_ = request.write();
    std::vector<uint8_t> control_data;
    if (usb_request_is_in(request.setup().bm_request_type())) {
      control_data.resize(request.setup().w_length());
      for (size_t i = 0; i < request.setup().w_length(); i++) {
        control_data[i] = static_cast<uint8_t>(i);
      }
    }
    completer.Reply(zx::ok(std::move(control_data)));
  }
  void SetConnected(SetConnectedRequest& request, SetConnectedCompleter::Sync& completer) override {
    store_completer_.reset();
    set_connected_history_.push_back(request.is_connected());
    if (stall_set_connected_) {
      pending_connected_value_ = request.is_connected();
      set_connected_completer_ = completer.ToAsync();
      return;
    }
    if (set_connected_status_ == ZX_OK) {
      connected_ = request.is_connected();
    }
    completer.Reply(zx::make_result(set_connected_status_));
  }
  bool connected() const { return connected_; }
  const std::vector<bool>& set_connected_history() const { return set_connected_history_; }
  void handle_unknown_method(fidl::UnknownMethodMetadata<fdci::UsbDciInterface> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer) override {
    ASSERT_FALSE(true);
  }
  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {}

 private:
  fidl::ServerBindingGroup<fdci::UsbDciInterface> bindings_;
  std::atomic_uint32_t expected_control_ = 0;
  std::optional<ControlCompleter::Async> store_completer_;
  libsync::Completion wait_for_control_;
  zx_status_t set_connected_status_ = ZX_OK;
  bool connected_ = false;
  bool stall_set_connected_ = false;
  bool pending_connected_value_ = false;
  std::optional<SetConnectedCompleter::Async> set_connected_completer_;
  std::vector<bool> set_connected_history_;
  std::vector<uint8_t> last_control_write_;
};

class TestEnvironment : public fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override { return zx::ok(); }

  FakeDci dci_;
  FakeUsbBus usb_bus_;
};

class UsbVirtualBusTestConfig final {
 public:
  using DriverType = UsbVirtualBus;
  using EnvironmentType = TestEnvironment;
};

class UsbVirtualBusTest : public testing::Test {
 protected:
  void SetUp() override {
    ASSERT_TRUE(driver_test_.StartDriver().is_ok());

    zx::result connect_result =
        driver_test().ConnectThroughDevfs<fuchsia_hardware_usb_virtual_bus::Bus>("usb-virtual-bus");
    EXPECT_TRUE(connect_result.is_ok());
    ASSERT_TRUE(connect_result->is_valid());
    virtual_bus_async_.Bind(std::move(*connect_result),
                            fdf::Dispatcher::GetCurrent()->async_dispatcher());
  }

  void TearDown() override {
    ASSERT_TRUE(driver_test_.StopDriver().is_ok());
    for (const auto& [addr, size] : mapped_vmos_) {
      EXPECT_EQ(zx::vmar::root_self()->unmap(addr, size), ZX_OK);
    }
    mapped_vmos_.clear();
  }

  zx_status_t ManualOnStartDci() {
    libsync::Completion done;
    zx_status_t out_status;
    driver_test().RunInDriverContext([&](UsbVirtualBus& driver) {
      driver.OnStartDci([&](zx_status_t status) {
        out_status = status;
        done.Signal();
      });
    });
    done.Wait();
    return out_status;
  }

  zx_status_t ManualOnStopDci() {
    libsync::Completion done;
    zx_status_t out_status;
    driver_test().RunInDriverContext([&](UsbVirtualBus& driver) {
      driver.OnStopDci([&](zx_status_t status) {
        out_status = status;
        done.Signal();
      });
    });
    done.Wait();
    return out_status;
  }

  UsbVirtualBus::ConnectedState GetState() {
    UsbVirtualBus::ConnectedState state;
    driver_test().RunInDriverContext(
        [&](UsbVirtualBus& driver) { state = driver.GetConnectedState(); });
    return state;
  }

  void EnableAndConnect() {
    Enable();
    Connect();
  }

  void Enable() {
    auto enable_result = virtual_bus().sync()->Enable();
    ASSERT_TRUE(enable_result.ok());
    ASSERT_EQ(enable_result->status, ZX_OK);

    auto [client_end, server_end] = fidl::Endpoints<fhci::UsbHciInterface>::Create();
    driver_test().RunInEnvironmentTypeContext(
        [&](TestEnvironment& env) { env.usb_bus_.Bind(std::move(server_end)); });
    driver_test().RunInDriverContext([&](UsbVirtualBus& driver) {
      ASSERT_TRUE(driver.SetBusInterface(std::move(client_end)).is_ok());
    });
    fidl::ClientEnd<fdci::UsbDciInterface> dci_client =
        driver_test().RunInEnvironmentTypeContext<fidl::ClientEnd<fdci::UsbDciInterface>>(
            [](TestEnvironment& env) { return env.dci_.Connect(); });
    driver_test().RunInDriverContext([&](UsbVirtualBus& driver) {
      zx::result result = driver.SetDciInterface(std::move(dci_client));
      ASSERT_TRUE(result.is_ok());
    });
  }

  // Helper to simulate a full connection sequence.
  void Connect() {
    // Manually trigger OnStartDci in the driver context. This simulates
    // the completion of the device-side (DCI) initialization which normally
    // happens when the peripheral driver calls StartController.
    EXPECT_EQ(ManualOnStartDci(), ZX_OK);

    auto connect_result_fidl = virtual_bus().sync()->Connect();
    ASSERT_TRUE(connect_result_fidl.ok());
    ASSERT_EQ(connect_result_fidl->status, ZX_OK);
  }

  template <typename Service>
  fidl::ClientEnd<fendpoint::Endpoint> ConnectToEndpoint(uint8_t ep_addr) {
    auto controller = driver_test().Connect<typename Service::Device>();
    EXPECT_TRUE(controller.is_ok());

    if constexpr (std::is_same<Service, fdci::UsbDciService>::value) {
      // Device needs to configure endpoint and set max_packet_size_
      auto result =
          fidl::WireCall(*controller)
              ->ConfigureEndpoint(
                  {.b_endpoint_address = ep_addr, .w_max_packet_size = kMaxPacketSize}, {});
      EXPECT_TRUE(result.ok());
      EXPECT_TRUE(result->is_ok());
    }

    auto [client_end, server_end] = fidl::Endpoints<fendpoint::Endpoint>::Create();
    if constexpr (std::is_same<Service, fdci::UsbDciService>::value) {
      auto result = fidl::WireCall(*controller)->ConnectToEndpoint(ep_addr, std::move(server_end));
      EXPECT_TRUE(result.ok());
      EXPECT_TRUE(result->is_ok());
    } else {
      auto result =
          fidl::WireCall(*controller)->ConnectToEndpoint(0, ep_addr, std::move(server_end));
      EXPECT_TRUE(result.ok());
      EXPECT_TRUE(result->is_ok());
    };
    return std::move(client_end);
  }

  // Registers one VMO and records its mapping for cleanup in TearDown().
  zx::result<uint8_t*> RegisterVmo(fidl::SyncClient<fendpoint::Endpoint>& client, size_t data_size,
                                   size_t id = 1) {
    std::vector<fendpoint::VmoInfo> vmo_infos;
    vmo_infos.emplace_back(std::move(fendpoint::VmoInfo().id(id).size(data_size)));
    auto result = client->RegisterVmos({std::move(vmo_infos)});
    if (!result.is_ok()) {
      ADD_FAILURE() << "RegisterVmos failed: " << result.error_value().FormatDescription();
      return zx::error(result.error_value().status());
    }
    if (result->vmos().size() != 1UL || result->vmos()[0].id() != id ||
        !result->vmos()[0].vmo().has_value()) {
      ADD_FAILURE() << "Unexpected RegisterVmos response";
      return zx::error(ZX_ERR_INTERNAL);
    }
    zx::vmo vmo = std::move(*result->vmos()[0].vmo());
    zx_vaddr_t mapped_addr = 0;
    zx_status_t status = zx::vmar::root_self()->map(ZX_VM_PERM_READ | ZX_VM_PERM_WRITE, 0, vmo, 0,
                                                    data_size, &mapped_addr);
    if (status != ZX_OK) {
      ADD_FAILURE() << "vmar::map failed: " << zx_status_get_string(status);
      return zx::error(status);
    }
    mapped_vmos_.emplace_back(mapped_addr, data_size);
    return zx::ok(reinterpret_cast<uint8_t*>(mapped_addr));
  }

  static void QueueBulkVmoRequest(fidl::SyncClient<fendpoint::Endpoint>& client, uint64_t vmo_id,
                                  size_t size) {
    std::vector<frequest::BufferRegion> buffer;
    buffer.emplace_back().vmo_id(vmo_id).offset(0).size(size);
    std::vector<frequest::Request> requests;
    requests.emplace_back(
        std::move(frequest::Request()
                      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
                      .data(std::move(buffer))));
    ASSERT_TRUE(client->QueueRequests(std::move(requests)).is_ok());
  }

  static void ExpectCompletionVmoId(const fendpoint::Completion& completion,
                                    uint64_t expected_vmo_id) {
    ASSERT_TRUE(completion.request().has_value());
    ASSERT_TRUE(completion.request()->data().has_value());
    ASSERT_FALSE(completion.request()->data()->empty());
    ASSERT_TRUE(completion.request()->data()->at(0).vmo_id().has_value());
    EXPECT_EQ(completion.request()->data()->at(0).vmo_id().value(), expected_vmo_id);
  }

  static void FenceEndpoint(fidl::SyncClient<fendpoint::Endpoint>& client) {
    auto info_res = client->GetInfo();
    ASSERT_TRUE(info_res.is_error());
    ASSERT_TRUE(info_res.error_value().is_domain_error())
        << info_res.error_value().FormatDescription();
    EXPECT_EQ(info_res.error_value().domain_error(), ZX_ERR_NOT_SUPPORTED);
  }

  fdf_testing::BackgroundDriverTest<UsbVirtualBusTestConfig>& driver_test() { return driver_test_; }
  fidl::WireSharedClient<fuchsia_hardware_usb_virtual_bus::Bus>& virtual_bus() {
    return virtual_bus_async_;
  }

 private:
  fdf_testing::BackgroundDriverTest<UsbVirtualBusTestConfig> driver_test_;
  fidl::WireSharedClient<fuchsia_hardware_usb_virtual_bus::Bus> virtual_bus_async_;
  std::vector<std::pair<zx_vaddr_t, size_t>> mapped_vmos_;
};

TEST_F(UsbVirtualBusTest, LifecycleTest) {
  // The driver should create a child node for the bus itself.
  driver_test().RunInNodeContext(
      [](fdf_testing::TestNode& node) { ASSERT_EQ(1UL, node.children().size()); });
}

TEST_F(UsbVirtualBusTest, EnableDisableTest) {
  auto enable_result = virtual_bus().sync()->Enable();
  ASSERT_TRUE(enable_result.ok());
  ASSERT_EQ(enable_result->status, ZX_OK);

  // After enabling, there should be two additional children: host and device.
  // The total children will be 3 (bus, host, device).
  driver_test().RunInNodeContext(
      [](fdf_testing::TestNode& node) { ASSERT_EQ(3UL, node.children().size()); });

  auto disable_result = virtual_bus().sync()->Disable();
  ASSERT_TRUE(disable_result.ok());
  ASSERT_EQ(disable_result->status, ZX_OK);

  // Disable() waits for child NodeController channels to close, so both children are already
  // removed and services unregistered when Disable() returns, allowing immediate re-enable.
  driver_test().RunInNodeContext(
      [](fdf_testing::TestNode& node) { ASSERT_EQ(1UL, node.children().size()); });

  auto reenable_result = virtual_bus().sync()->Enable();
  ASSERT_TRUE(reenable_result.ok());
  ASSERT_EQ(reenable_result->status, ZX_OK);
  driver_test().RunInNodeContext(
      [](fdf_testing::TestNode& node) { ASSERT_EQ(3UL, node.children().size()); });
}

TEST_F(UsbVirtualBusTest, ReconnectTest) {
  EnableAndConnect();
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kConnected);

  auto disconnect_result = virtual_bus().sync()->Disconnect();
  ASSERT_TRUE(disconnect_result.ok());
  ASSERT_EQ(disconnect_result->status, ZX_OK);
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnected);

  // Re-asserting DCI pull-up while the cable is unplugged leaves the link disconnected until
  // Bus.Connect() plugs the cable back in.
  EXPECT_EQ(ManualOnStartDci(), ZX_OK);
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnected);

  auto connect_result_fidl = virtual_bus().sync()->Connect();
  ASSERT_TRUE(connect_result_fidl.ok());
  ASSERT_EQ(connect_result_fidl->status, ZX_OK);
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kConnected);
}

TEST_F(UsbVirtualBusTest, ConcurrentConnectOverlapTest) {
  Enable();
  ASSERT_EQ(ManualOnStartDci(), ZX_OK);
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnected);

  // 1. Stall AddDevice in the fake bus.
  driver_test().RunInEnvironmentTypeContext(
      [](TestEnvironment& env) { env.usb_bus_.set_stall_add_device(true); });

  // 2. Start connection asynchronously. It will stall in AddDevice.
  bool connect_done = false;
  virtual_bus()->Connect().Then(
      [&](fidl::WireUnownedResult<fuchsia_hardware_usb_virtual_bus::Bus::Connect>& result) {
        ASSERT_TRUE(result.ok());
        connect_done = true;
      });

  // Wait until the driver context enters kConnecting.
  // We use RunUntil with a simple check to advance the dispatcher.
  driver_test().runtime().RunUntil(
      [&]() { return GetState() == UsbVirtualBus::ConnectedState::kConnecting; });
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kConnecting);

  // 3. Trigger disconnect while connecting - should still return BAD_STATE
  // for now as cross-operation overlap (Connect vs Disconnect) is rejected.
  {
    ASSERT_FALSE(connect_done);
    auto result = virtual_bus().sync()->Disconnect();
    ASSERT_TRUE(result.ok());
    ASSERT_EQ(result->status, ZX_ERR_BAD_STATE);
  }

  // 4. Trigger another connect while connecting - should now be queued and return ZX_OK.
  bool connect_2_done = false;
  virtual_bus()->Connect().Then(
      [&](fidl::WireUnownedResult<fuchsia_hardware_usb_virtual_bus::Bus::Connect>& result) {
        ASSERT_TRUE(result.ok());
        ASSERT_EQ(result->status, ZX_OK);
        connect_2_done = true;
      });

  // Wait for the in-flight connect to reach the fake bus.
  driver_test().runtime().RunUntil([&]() {
    return driver_test().RunInEnvironmentTypeContext<bool>(
        [](TestEnvironment& env) { return env.usb_bus_.has_saved_add_device_completer(); });
  });

  // 5. Unstall AddDevice and wait for both connections to complete.
  driver_test().RunInEnvironmentTypeContext(
      [](TestEnvironment& env) { env.usb_bus_.signal_add_device(); });

  driver_test().runtime().RunUntil([&]() { return connect_done && connect_2_done; });
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kConnected);
}

TEST_F(UsbVirtualBusTest, ConcurrentDisconnectOverlapTest) {
  EnableAndConnect();

  // 1. Stall RemoveDevice in the fake bus.
  driver_test().RunInEnvironmentTypeContext(
      [](TestEnvironment& env) { env.usb_bus_.set_stall_remove_device(true); });

  // 2. Start disconnect asynchronously. It will stall in RemoveDevice.
  bool disconnect_done = false;
  virtual_bus()->Disconnect().Then(
      [&](fidl::WireUnownedResult<fuchsia_hardware_usb_virtual_bus::Bus::Disconnect>& result) {
        ASSERT_TRUE(result.ok());
        disconnect_done = true;
      });

  driver_test().runtime().RunUntil(
      [&]() { return GetState() == UsbVirtualBus::ConnectedState::kDisconnecting; });
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnecting);

  // 3. Trigger connect while disconnecting - should return BAD_STATE.
  {
    ASSERT_FALSE(disconnect_done);
    auto result = virtual_bus().sync()->Connect();
    ASSERT_TRUE(result.ok());
    ASSERT_EQ(result->status, ZX_ERR_BAD_STATE);
  }

  // 4. Trigger another disconnect while disconnecting - should now be queued and return ZX_OK.
  bool disconnect_2_done = false;
  virtual_bus()->Disconnect().Then(
      [&](fidl::WireUnownedResult<fuchsia_hardware_usb_virtual_bus::Bus::Disconnect>& result) {
        ASSERT_TRUE(result.ok());
        ASSERT_EQ(result->status, ZX_OK);
        disconnect_2_done = true;
      });

  // Wait for the in-flight disconnect to reach the fake bus.
  driver_test().runtime().RunUntil([&]() {
    return driver_test().RunInEnvironmentTypeContext<bool>(
        [](TestEnvironment& env) { return env.usb_bus_.has_saved_remove_device_completer(); });
  });

  // 5. Unstall RemoveDevice and wait for both to complete.
  driver_test().RunInEnvironmentTypeContext(
      [](TestEnvironment& env) { env.usb_bus_.signal_remove_device(); });

  driver_test().runtime().RunUntil([&]() { return disconnect_done && disconnect_2_done; });
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnected);
}

TEST_F(UsbVirtualBusTest, DciInitiatedConnectOverlapTest) {
  Enable();

  // 1. Stall AddDevice in the fake bus.
  driver_test().RunInEnvironmentTypeContext(
      [](TestEnvironment& env) { env.usb_bus_.set_stall_add_device(true); });

  // 2. Plug in the cable before DCI starts: Connect() records cable_connected_ and returns ZX_OK
  // without enumerating while the peripheral pull-up is still off.
  auto initial_connect = virtual_bus().sync()->Connect();
  ASSERT_TRUE(initial_connect.ok());
  ASSERT_EQ(initial_connect->status, ZX_OK);
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnected);

  // 3. Peripheral driver starts DCI. Because the cable is already connected, the link starts
  // connecting and stalls in AddDevice.
  ASSERT_EQ(ManualOnStartDci(), ZX_OK);
  driver_test().runtime().RunUntil(
      [&] { return GetState() == UsbVirtualBus::ConnectedState::kConnecting; });

  // 4. Another FIDL Connect() while the DCI-initiated connect is in flight coalesces onto it.
  bool fidl_connect_done = false;
  virtual_bus()->Connect().Then(
      [&](fidl::WireUnownedResult<fuchsia_hardware_usb_virtual_bus::Bus::Connect>& result) {
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          EXPECT_EQ(result->status, ZX_OK);
        }
        fidl_connect_done = true;
      });

  driver_test().runtime().RunUntil([&] {
    return driver_test().RunInEnvironmentTypeContext<bool>(
        [](TestEnvironment& env) { return env.usb_bus_.has_saved_add_device_completer(); });
  });
  auto enable_result = virtual_bus().sync()->Enable();
  EXPECT_TRUE(enable_result.ok());
  if (enable_result.ok()) {
    EXPECT_EQ(enable_result->status, ZX_OK);
  }
  driver_test().runtime().RunUntilIdle();
  EXPECT_FALSE(fidl_connect_done);

  // 5. Unstall and verify the coalesced Connect() completes once connected.
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.usb_bus_.set_stall_add_device(false);
    env.usb_bus_.signal_add_device();
  });

  driver_test().runtime().RunUntil([&] { return fidl_connect_done; });
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kConnected);
}

TEST_F(UsbVirtualBusTest, DciInitiatedConnectWhileDisconnectingTest) {
  EnableAndConnect();

  // 1. Stall RemoveDevice in the fake bus.
  driver_test().RunInEnvironmentTypeContext(
      [](TestEnvironment& env) { env.usb_bus_.set_stall_remove_device(true); });

  // 2. Unplug the cable asynchronously. It will stall in RemoveDevice.
  bool disconnect_done = false;
  virtual_bus()->Disconnect().Then(
      [&](fidl::WireUnownedResult<fuchsia_hardware_usb_virtual_bus::Bus::Disconnect>& result) {
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          EXPECT_EQ(result->status, ZX_OK);
        }
        disconnect_done = true;
      });

  driver_test().runtime().RunUntil([&] {
    return driver_test().RunInEnvironmentTypeContext<bool>(
        [](TestEnvironment& env) { return env.usb_bus_.has_saved_remove_device_completer(); });
  });
  EXPECT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnecting);

  // 3. Peripheral driver starts DCI while the cable disconnect is in flight. Because the cable is
  // unplugged, this must not reconnect the link once RemoveDevice finishes.
  EXPECT_EQ(ManualOnStartDci(), ZX_OK);
  EXPECT_FALSE(disconnect_done);

  // 4. Unblock RemoveDevice and verify the bus stays disconnected until the cable is replugged.
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.usb_bus_.set_stall_remove_device(false);
    env.usb_bus_.signal_remove_device();
  });

  driver_test().runtime().RunUntil([&] { return disconnect_done; });
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnected);

  auto reconnect = virtual_bus().sync()->Connect();
  ASSERT_TRUE(reconnect.ok());
  ASSERT_EQ(reconnect->status, ZX_OK);
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kConnected);
}

TEST_F(UsbVirtualBusTest, ThreeStepConnectDisconnectConnectOverlapTest) {
  Enable();

  // 1. Stall AddDevice in the fake bus and plug in the cable before DCI starts.
  driver_test().RunInEnvironmentTypeContext(
      [](TestEnvironment& env) { env.usb_bus_.set_stall_add_device(true); });
  ASSERT_EQ(virtual_bus().sync()->Connect()->status, ZX_OK);
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnected);

  // 2. Peripheral driver starts DCI (Connect #1 enters kConnecting and stalls in AddDevice).
  ASSERT_EQ(ManualOnStartDci(), ZX_OK);
  driver_test().runtime().RunUntil([&] {
    return driver_test().RunInEnvironmentTypeContext<bool>(
        [](TestEnvironment& env) { return env.usb_bus_.has_saved_add_device_completer(); });
  });
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kConnecting);

  // 3. While Connect #1 is still in kConnecting, simulate peripheral bounce:
  // StopController (OnStopDci) immediately followed by StartController (OnStartDci).
  ASSERT_EQ(ManualOnStopDci(), ZX_OK);
  ASSERT_EQ(ManualOnStartDci(), ZX_OK);

  // 4. Unblock AddDevice for Connect #1 and verify the bus runs a full disconnect and reconnect.
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.usb_bus_.set_stall_add_device(false);
    env.usb_bus_.signal_add_device();
  });

  driver_test().runtime().RunUntil([&] {
    return GetState() == UsbVirtualBus::ConnectedState::kConnected &&
           driver_test().RunInEnvironmentTypeContext<bool>(
               [](TestEnvironment& env) { return env.usb_bus_.add_device_count() == 2; });
  });
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kConnected);
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    EXPECT_EQ(env.usb_bus_.add_device_count(), 2UL);
    EXPECT_EQ(env.usb_bus_.remove_device_count(), 1UL);
  });
}

TEST_F(UsbVirtualBusTest, ThreeStepDisconnectConnectDisconnectOverlapTest) {
  EnableAndConnect();

  // 1. Stall RemoveDevice in the fake bus.
  driver_test().RunInEnvironmentTypeContext(
      [](TestEnvironment& env) { env.usb_bus_.set_stall_remove_device(true); });

  // 2. Peripheral driver stops DCI (Disconnect #1 enters kDisconnecting and stalls in
  // RemoveDevice).
  ASSERT_EQ(ManualOnStopDci(), ZX_OK);
  driver_test().runtime().RunUntil([&] {
    return driver_test().RunInEnvironmentTypeContext<bool>(
        [](TestEnvironment& env) { return env.usb_bus_.has_saved_remove_device_completer(); });
  });
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnecting);

  // 3. While Disconnect #1 is still in kDisconnecting, StartController (OnStartDci) is called
  // followed by StopController (OnStopDci).
  ASSERT_EQ(ManualOnStartDci(), ZX_OK);
  ASSERT_EQ(ManualOnStopDci(), ZX_OK);

  // 4. Unblock RemoveDevice for Disconnect #1 and verify the bus remains disconnected.
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.usb_bus_.set_stall_remove_device(false);
    env.usb_bus_.signal_remove_device();
  });

  driver_test().runtime().RunUntil(
      [&] { return GetState() == UsbVirtualBus::ConnectedState::kDisconnected; });
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnected);
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    EXPECT_EQ(env.usb_bus_.add_device_count(), 1UL);
    EXPECT_EQ(env.usb_bus_.remove_device_count(), 1UL);
  });
}

TEST_F(UsbVirtualBusTest, NoPrematureConnectBeforeCableOrDciTest) {
  Enable();

  // Starting DCI alone does not enumerate until Bus.Connect() plugs in the cable.
  ASSERT_EQ(ManualOnStartDci(), ZX_OK);
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnected);
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    EXPECT_EQ(env.usb_bus_.add_device_count(), 0UL);
    EXPECT_FALSE(env.dci_.connected());
  });

  // Stopping DCI and plugging in the cable alone also stays disconnected until DCI starts.
  ASSERT_EQ(ManualOnStopDci(), ZX_OK);
  auto connect_res = virtual_bus().sync()->Connect();
  ASSERT_TRUE(connect_res.ok());
  ASSERT_EQ(connect_res->status, ZX_OK);
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnected);
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    EXPECT_EQ(env.usb_bus_.add_device_count(), 0UL);
    EXPECT_FALSE(env.dci_.connected());
  });

  // Starting DCI now brings the link up automatically.
  ASSERT_EQ(ManualOnStartDci(), ZX_OK);
  driver_test().runtime().RunUntil(
      [&] { return GetState() == UsbVirtualBus::ConnectedState::kConnected; });
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    EXPECT_EQ(env.usb_bus_.add_device_count(), 1UL);
    EXPECT_TRUE(env.dci_.connected());
  });
}

TEST_F(UsbVirtualBusTest, FidlConnectDuringDciBounceTest) {
  EnableAndConnect();

  // 1. Stall RemoveDevice so the DCI-initiated disconnect stays in flight.
  driver_test().RunInEnvironmentTypeContext(
      [](TestEnvironment& env) { env.usb_bus_.set_stall_remove_device(true); });

  ASSERT_EQ(ManualOnStopDci(), ZX_OK);
  driver_test().runtime().RunUntil([&] {
    return driver_test().RunInEnvironmentTypeContext<bool>(
        [](TestEnvironment& env) { return env.usb_bus_.has_saved_remove_device_completer(); });
  });
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnecting);

  // 2. Window 1: Bus.Connect() while DCI is stopped (dci_started_ == false) succeeds immediately
  // without failing ZX_ERR_BAD_STATE.
  auto window1_connect = virtual_bus().sync()->Connect();
  ASSERT_TRUE(window1_connect.ok());
  ASSERT_EQ(window1_connect->status, ZX_OK);

  // 3. Window 2: Peripheral restarts DCI while RemoveDevice is still stalled. A subsequent
  // Bus.Connect() waits for the disconnect and automatic reconnect to finish before returning OK.
  ASSERT_EQ(ManualOnStartDci(), ZX_OK);
  bool connect_done = false;
  zx_status_t connect_status = ZX_ERR_INTERNAL;
  virtual_bus()->Connect().Then(
      [&](fidl::WireUnownedResult<fuchsia_hardware_usb_virtual_bus::Bus::Connect>& result) {
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          connect_status = result->status;
        }
        connect_done = true;
      });

  auto enable_result = virtual_bus().sync()->Enable();
  EXPECT_TRUE(enable_result.ok());
  if (enable_result.ok()) {
    EXPECT_EQ(enable_result->status, ZX_OK);
  }
  driver_test().runtime().RunUntilIdle();
  EXPECT_FALSE(connect_done);

  // 4. Unblock RemoveDevice and verify Connect() completes with ZX_OK once the reconnect finishes.
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.usb_bus_.set_stall_remove_device(false);
    env.usb_bus_.signal_remove_device();
  });

  driver_test().runtime().RunUntil(
      [&] { return connect_done && GetState() == UsbVirtualBus::ConnectedState::kConnected; });
  ASSERT_EQ(connect_status, ZX_OK);
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kConnected);
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    EXPECT_EQ(env.usb_bus_.add_device_count(), 2UL);
    EXPECT_EQ(env.usb_bus_.remove_device_count(), 1UL);
  });
}

TEST_F(UsbVirtualBusTest, FidlDisconnectDuringDciBounceTest) {
  EnableAndConnect();

  // 1. Stall RemoveDevice and bounce DCI (Stop -> Start) while cable_connected_ is true.
  driver_test().RunInEnvironmentTypeContext(
      [](TestEnvironment& env) { env.usb_bus_.set_stall_remove_device(true); });
  ASSERT_EQ(ManualOnStopDci(), ZX_OK);
  driver_test().runtime().RunUntil([&] {
    return driver_test().RunInEnvironmentTypeContext<bool>(
        [](TestEnvironment& env) { return env.usb_bus_.has_saved_remove_device_completer(); });
  });
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnecting);
  ASSERT_EQ(ManualOnStartDci(), ZX_OK);

  // 2. Unplugging the cable via FIDL Disconnect() while no FIDL Connect() is in flight clears
  // cable_connected_, waits for the disconnect to finish, and prevents the DCI reconnect.
  bool disconnect_done = false;
  zx_status_t disconnect_status = ZX_ERR_INTERNAL;
  virtual_bus()->Disconnect().Then(
      [&](fidl::WireUnownedResult<fuchsia_hardware_usb_virtual_bus::Bus::Disconnect>& result) {
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          disconnect_status = result->status;
        }
        disconnect_done = true;
      });

  auto enable_result = virtual_bus().sync()->Enable();
  EXPECT_TRUE(enable_result.ok());
  if (enable_result.ok()) {
    EXPECT_EQ(enable_result->status, ZX_OK);
  }
  driver_test().runtime().RunUntilIdle();
  EXPECT_FALSE(disconnect_done);

  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.usb_bus_.set_stall_remove_device(false);
    env.usb_bus_.signal_remove_device();
  });

  driver_test().runtime().RunUntil([&] { return disconnect_done; });
  EXPECT_EQ(disconnect_status, ZX_OK);
  EXPECT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnected);
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    EXPECT_EQ(env.usb_bus_.add_device_count(), 1UL);
    EXPECT_EQ(env.usb_bus_.remove_device_count(), 1UL);
  });
}

TEST_F(UsbVirtualBusTest, FidlDisconnectDuringDciInitiatedConnectTest) {
  Enable();
  ASSERT_EQ(virtual_bus().sync()->Connect()->status, ZX_OK);

  driver_test().RunInEnvironmentTypeContext(
      [](TestEnvironment& env) { env.usb_bus_.set_stall_add_device(true); });
  ASSERT_EQ(ManualOnStartDci(), ZX_OK);
  driver_test().runtime().RunUntil([&] {
    return driver_test().RunInEnvironmentTypeContext<bool>(
        [](TestEnvironment& env) { return env.usb_bus_.has_saved_add_device_completer(); });
  });
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kConnecting);

  // Unplugging the cable while a DCI-initiated connect is in flight waits for teardown and ends in
  // kDisconnected.
  bool disconnect_done = false;
  zx_status_t disconnect_status = ZX_ERR_INTERNAL;
  virtual_bus()->Disconnect().Then(
      [&](fidl::WireUnownedResult<fuchsia_hardware_usb_virtual_bus::Bus::Disconnect>& result) {
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          disconnect_status = result->status;
        }
        disconnect_done = true;
      });

  auto enable_result = virtual_bus().sync()->Enable();
  EXPECT_TRUE(enable_result.ok());
  if (enable_result.ok()) {
    EXPECT_EQ(enable_result->status, ZX_OK);
  }
  driver_test().runtime().RunUntilIdle();
  EXPECT_FALSE(disconnect_done);

  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.usb_bus_.set_stall_add_device(false);
    env.usb_bus_.signal_add_device();
  });

  driver_test().runtime().RunUntil([&] { return disconnect_done; });
  EXPECT_EQ(disconnect_status, ZX_OK);
  EXPECT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnected);
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    EXPECT_EQ(env.usb_bus_.add_device_count(), 1UL);
    EXPECT_EQ(env.usb_bus_.remove_device_count(), 1UL);
  });
}

TEST_F(UsbVirtualBusTest, FidlConnectDuringDciBounceCanceledByDisableTest) {
  EnableAndConnect();

  driver_test().RunInEnvironmentTypeContext(
      [](TestEnvironment& env) { env.usb_bus_.set_stall_remove_device(true); });

  ASSERT_EQ(ManualOnStopDci(), ZX_OK);
  driver_test().runtime().RunUntil([&] {
    return driver_test().RunInEnvironmentTypeContext<bool>(
        [](TestEnvironment& env) { return env.usb_bus_.has_saved_remove_device_completer(); });
  });
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnecting);
  ASSERT_EQ(ManualOnStartDci(), ZX_OK);

  bool connect_done = false;
  zx_status_t connect_status = ZX_OK;
  virtual_bus()->Connect().Then(
      [&](fidl::WireUnownedResult<fuchsia_hardware_usb_virtual_bus::Bus::Connect>& result) {
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          connect_status = result->status;
        }
        connect_done = true;
      });

  auto enable_result = virtual_bus().sync()->Enable();
  EXPECT_TRUE(enable_result.ok());
  if (enable_result.ok()) {
    EXPECT_EQ(enable_result->status, ZX_OK);
  }
  driver_test().runtime().RunUntilIdle();
  EXPECT_FALSE(connect_done);

  bool disable_done = false;
  zx_status_t disable_status = ZX_ERR_INTERNAL;
  virtual_bus()->Disable().Then(
      [&](fidl::WireUnownedResult<fuchsia_hardware_usb_virtual_bus::Bus::Disable>& result) {
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          disable_status = result->status;
        }
        disable_done = true;
      });

  // Disable() cancels the pending Connect() callback synchronously while RemoveDevice is still
  // stalled; wait for that cancellation before unblocking RemoveDevice.
  driver_test().runtime().RunUntil([&] { return connect_done; });
  EXPECT_EQ(connect_status, ZX_ERR_BAD_STATE);
  EXPECT_FALSE(disable_done);

  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.usb_bus_.set_stall_remove_device(false);
    env.usb_bus_.signal_remove_device();
  });

  driver_test().runtime().RunUntil([&] { return disable_done; });
  EXPECT_EQ(disable_status, ZX_OK);
  EXPECT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnected);
}

TEST_F(UsbVirtualBusTest, DciDropsWhileFidlConnectQueuedTest) {
  EnableAndConnect();

  driver_test().RunInEnvironmentTypeContext(
      [](TestEnvironment& env) { env.usb_bus_.set_stall_remove_device(true); });

  ASSERT_EQ(ManualOnStopDci(), ZX_OK);
  driver_test().runtime().RunUntil([&] {
    return driver_test().RunInEnvironmentTypeContext<bool>(
        [](TestEnvironment& env) { return env.usb_bus_.has_saved_remove_device_completer(); });
  });
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnecting);

  // Peripheral restarts DCI while RemoveDevice is stalled, so Bus.Connect() queues waiting for
  // the reconnect.
  ASSERT_EQ(ManualOnStartDci(), ZX_OK);
  bool connect_done = false;
  zx_status_t connect_status = ZX_ERR_INTERNAL;
  virtual_bus()->Connect().Then(
      [&](fidl::WireUnownedResult<fuchsia_hardware_usb_virtual_bus::Bus::Connect>& result) {
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          connect_status = result->status;
        }
        connect_done = true;
      });

  auto enable_result = virtual_bus().sync()->Enable();
  EXPECT_TRUE(enable_result.ok());
  if (enable_result.ok()) {
    EXPECT_EQ(enable_result->status, ZX_OK);
  }
  driver_test().runtime().RunUntilIdle();
  EXPECT_FALSE(connect_done);

  // Peripheral drops DCI again before RemoveDevice finishes. Once RemoveDevice completes, the
  // queued Connect() must complete with ZX_OK instead of hanging, while the link stays down.
  EXPECT_EQ(ManualOnStopDci(), ZX_OK);
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.usb_bus_.set_stall_remove_device(false);
    env.usb_bus_.signal_remove_device();
  });

  driver_test().runtime().RunUntil([&] { return connect_done; });
  EXPECT_EQ(connect_status, ZX_OK);
  EXPECT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnected);
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    EXPECT_EQ(env.usb_bus_.add_device_count(), 1UL);
    EXPECT_EQ(env.usb_bus_.remove_device_count(), 1UL);
  });
}

TEST_F(UsbVirtualBusTest, DciBounceDuringInFlightDciSetConnectedTest) {
  Enable();
  ASSERT_EQ(virtual_bus().sync()->Connect()->status, ZX_OK);

  // Stall DCI SetConnected(true) so the link stays in kConnecting before HCI AddDevice runs.
  driver_test().RunInEnvironmentTypeContext(
      [](TestEnvironment& env) { env.dci_.set_stall_set_connected(true); });

  ASSERT_EQ(ManualOnStartDci(), ZX_OK);
  driver_test().runtime().RunUntil([&] {
    return driver_test().RunInEnvironmentTypeContext<bool>(
        [](TestEnvironment& env) { return env.dci_.has_saved_set_connected_completer(); });
  });
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kConnecting);

  // Bounce DCI while SetConnected(true) is still in flight.
  ASSERT_EQ(ManualOnStopDci(), ZX_OK);
  ASSERT_EQ(ManualOnStartDci(), ZX_OK);

  // Unblock SetConnected. OnDciConnectCompleted must abort into disconnect before enumerating
  // HCI once on the clean reconnect.
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.dci_.set_stall_set_connected(false);
    env.dci_.signal_set_connected();
  });

  driver_test().runtime().RunUntil(
      [&] { return GetState() == UsbVirtualBus::ConnectedState::kConnected; });
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    EXPECT_EQ(env.usb_bus_.add_device_count(), 1UL);
    EXPECT_EQ(env.usb_bus_.remove_device_count(), 0UL);
    EXPECT_TRUE(env.dci_.connected());
    EXPECT_EQ(env.dci_.set_connected_history(), (std::vector<bool>{true, false, true}));
  });
}

TEST_F(UsbVirtualBusTest, DisconnectDuringFailingDciInitiatedConnectTest) {
  Enable();
  ASSERT_EQ(virtual_bus().sync()->Connect()->status, ZX_OK);

  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.usb_bus_.set_add_device_status(ZX_ERR_INTERNAL);
    env.usb_bus_.set_stall_add_device(true);
  });

  ASSERT_EQ(ManualOnStartDci(), ZX_OK);
  driver_test().runtime().RunUntil([&] {
    return driver_test().RunInEnvironmentTypeContext<bool>(
        [](TestEnvironment& env) { return env.usb_bus_.has_saved_add_device_completer(); });
  });
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kConnecting);

  // Unplug the cable while the DCI-initiated connect is stalled in AddDevice.
  bool disconnect_done = false;
  zx_status_t disconnect_status = ZX_ERR_INTERNAL;
  virtual_bus()->Disconnect().Then(
      [&](fidl::WireUnownedResult<fuchsia_hardware_usb_virtual_bus::Bus::Disconnect>& result) {
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          disconnect_status = result->status;
        }
        disconnect_done = true;
      });

  auto enable_result = virtual_bus().sync()->Enable();
  EXPECT_TRUE(enable_result.ok());
  if (enable_result.ok()) {
    EXPECT_EQ(enable_result->status, ZX_OK);
  }
  driver_test().runtime().RunUntilIdle();
  EXPECT_FALSE(disconnect_done);

  // Fail AddDevice. RollbackDciOnConnectFailure must clear DCI connected state and complete the
  // waiting Disconnect() with ZX_OK.
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.usb_bus_.set_stall_add_device(false);
    env.usb_bus_.signal_add_device();
  });

  driver_test().runtime().RunUntil([&] { return disconnect_done; });
  EXPECT_EQ(disconnect_status, ZX_OK);
  EXPECT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnected);
  driver_test().RunInEnvironmentTypeContext(
      [](TestEnvironment& env) { EXPECT_FALSE(env.dci_.connected()); });
}

TEST_F(UsbVirtualBusTest, DisableDuringFailedConnectRollbackTest) {
  Enable();
  ASSERT_EQ(ManualOnStartDci(), ZX_OK);

  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.usb_bus_.set_add_device_status(ZX_ERR_INTERNAL);
    env.usb_bus_.set_stall_add_device(true);
  });

  bool connect_done = false;
  zx_status_t connect_status = ZX_OK;
  virtual_bus()->Connect().Then(
      [&](fidl::WireUnownedResult<fuchsia_hardware_usb_virtual_bus::Bus::Connect>& result) {
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          connect_status = result->status;
        }
        connect_done = true;
      });

  driver_test().runtime().RunUntil([&] {
    return driver_test().RunInEnvironmentTypeContext<bool>(
        [](TestEnvironment& env) { return env.usb_bus_.has_saved_add_device_completer(); });
  });

  // Stall DCI SetConnected(false) rollback and configure it to fail so we also exercise rollback
  // error handling while Disable() is waiting.
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.dci_.set_stall_set_connected(true);
    env.dci_.set_set_connected_status(ZX_ERR_INTERNAL);
    env.usb_bus_.set_stall_add_device(false);
    env.usb_bus_.signal_add_device();
  });

  driver_test().runtime().RunUntil([&] {
    return driver_test().RunInEnvironmentTypeContext<bool>(
        [](TestEnvironment& env) { return env.dci_.has_saved_set_connected_completer(); });
  });
  EXPECT_FALSE(connect_done);

  bool disable_done = false;
  zx_status_t disable_status = ZX_ERR_INTERNAL;
  virtual_bus()->Disable().Then(
      [&](fidl::WireUnownedResult<fuchsia_hardware_usb_virtual_bus::Bus::Disable>& result) {
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          disable_status = result->status;
        }
        disable_done = true;
      });

  driver_test().runtime().RunUntil([&] { return connect_done; });
  EXPECT_EQ(connect_status, ZX_ERR_BAD_STATE);
  EXPECT_FALSE(disable_done);

  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.dci_.set_stall_set_connected(false);
    env.dci_.signal_set_connected();
  });

  driver_test().runtime().RunUntil([&] { return disable_done; });
  EXPECT_EQ(disable_status, ZX_OK);
  EXPECT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnected);
}

TEST_F(UsbVirtualBusTest, DciBounceDuringFailingConnectRetriesTest) {
  Enable();
  ASSERT_EQ(ManualOnStartDci(), ZX_OK);

  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.usb_bus_.set_add_device_status(ZX_ERR_INTERNAL);
    env.usb_bus_.set_stall_add_device(true);
  });

  bool connect_done = false;
  zx_status_t connect_status = ZX_ERR_INTERNAL;
  virtual_bus()->Connect().Then(
      [&](fidl::WireUnownedResult<fuchsia_hardware_usb_virtual_bus::Bus::Connect>& result) {
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          connect_status = result->status;
        }
        connect_done = true;
      });

  driver_test().runtime().RunUntil([&] {
    return driver_test().RunInEnvironmentTypeContext<bool>(
        [](TestEnvironment& env) { return env.usb_bus_.has_saved_add_device_completer(); });
  });
  EXPECT_EQ(GetState(), UsbVirtualBus::ConnectedState::kConnecting);

  // Peripheral bounces DCI while the old AddDevice is in flight.
  EXPECT_EQ(ManualOnStopDci(), ZX_OK);
  EXPECT_EQ(ManualOnStartDci(), ZX_OK);
  EXPECT_FALSE(connect_done);

  // Fail the first AddDevice while allowing the retry to succeed.
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.usb_bus_.set_stall_add_device(false);
    env.usb_bus_.signal_add_device();
    env.usb_bus_.set_add_device_status(ZX_OK);
  });

  driver_test().runtime().RunUntil(
      [&] { return connect_done && GetState() == UsbVirtualBus::ConnectedState::kConnected; });
  EXPECT_EQ(connect_status, ZX_OK);
  EXPECT_EQ(GetState(), UsbVirtualBus::ConnectedState::kConnected);
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    EXPECT_EQ(env.usb_bus_.add_device_count(), 2UL);
    EXPECT_EQ(env.usb_bus_.remove_device_count(), 0UL);
    EXPECT_TRUE(env.dci_.connected());
    EXPECT_EQ(env.dci_.set_connected_history(), (std::vector<bool>{true, false, true}));
  });
}

TEST_F(UsbVirtualBusTest, DciStopDuringFailingConnectCompletesConnectOkTest) {
  Enable();
  ASSERT_EQ(ManualOnStartDci(), ZX_OK);

  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.usb_bus_.set_add_device_status(ZX_ERR_INTERNAL);
    env.usb_bus_.set_stall_add_device(true);
  });

  bool connect_done = false;
  zx_status_t connect_status = ZX_ERR_INTERNAL;
  virtual_bus()->Connect().Then(
      [&](fidl::WireUnownedResult<fuchsia_hardware_usb_virtual_bus::Bus::Connect>& result) {
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          connect_status = result->status;
        }
        connect_done = true;
      });

  driver_test().runtime().RunUntil([&] {
    return driver_test().RunInEnvironmentTypeContext<bool>(
        [](TestEnvironment& env) { return env.usb_bus_.has_saved_add_device_completer(); });
  });
  EXPECT_EQ(GetState(), UsbVirtualBus::ConnectedState::kConnecting);

  // Peripheral stops DCI and leaves it stopped while the old AddDevice is in flight.
  EXPECT_EQ(ManualOnStopDci(), ZX_OK);
  EXPECT_FALSE(connect_done);

  // Fail AddDevice. Because DCI stopped during the connect while the cable remains attached,
  // waiting Connect() completes with ZX_OK and the bus settles in kDisconnected.
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.usb_bus_.set_stall_add_device(false);
    env.usb_bus_.signal_add_device();
  });

  driver_test().runtime().RunUntil([&] { return connect_done; });
  EXPECT_EQ(connect_status, ZX_OK);
  EXPECT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnected);
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    EXPECT_EQ(env.usb_bus_.add_device_count(), 1UL);
    EXPECT_EQ(env.usb_bus_.remove_device_count(), 0UL);
    EXPECT_FALSE(env.dci_.connected());
    EXPECT_EQ(env.dci_.set_connected_history(), (std::vector<bool>{true, false}));
  });
}

TEST_F(UsbVirtualBusTest, DciBounceDuringRollbackRetriesTest) {
  Enable();
  ASSERT_EQ(ManualOnStartDci(), ZX_OK);

  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.usb_bus_.set_add_device_status(ZX_ERR_INTERNAL);
    env.usb_bus_.set_stall_add_device(true);
  });

  bool connect_done = false;
  zx_status_t connect_status = ZX_ERR_INTERNAL;
  virtual_bus()->Connect().Then(
      [&](fidl::WireUnownedResult<fuchsia_hardware_usb_virtual_bus::Bus::Connect>& result) {
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          connect_status = result->status;
        }
        connect_done = true;
      });

  driver_test().runtime().RunUntil([&] {
    return driver_test().RunInEnvironmentTypeContext<bool>(
        [](TestEnvironment& env) { return env.usb_bus_.has_saved_add_device_completer(); });
  });

  // Fail AddDevice and stall DCI SetConnected(false) rollback.
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.dci_.set_stall_set_connected(true);
    env.usb_bus_.set_stall_add_device(false);
    env.usb_bus_.signal_add_device();
    env.usb_bus_.set_add_device_status(ZX_OK);
  });

  driver_test().runtime().RunUntil([&] {
    return driver_test().RunInEnvironmentTypeContext<bool>(
        [](TestEnvironment& env) { return env.dci_.has_saved_set_connected_completer(); });
  });
  EXPECT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnecting);
  EXPECT_FALSE(connect_done);

  // Bounce DCI while rollback is in flight, then unblock rollback and verify Connect() retries
  // and completes with ZX_OK.
  EXPECT_EQ(ManualOnStopDci(), ZX_OK);
  EXPECT_EQ(ManualOnStartDci(), ZX_OK);

  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.dci_.set_stall_set_connected(false);
    env.dci_.signal_set_connected();
  });

  driver_test().runtime().RunUntil(
      [&] { return connect_done && GetState() == UsbVirtualBus::ConnectedState::kConnected; });
  EXPECT_EQ(connect_status, ZX_OK);
  EXPECT_EQ(GetState(), UsbVirtualBus::ConnectedState::kConnected);
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    EXPECT_EQ(env.usb_bus_.add_device_count(), 2UL);
    EXPECT_EQ(env.usb_bus_.remove_device_count(), 0UL);
    EXPECT_TRUE(env.dci_.connected());
    EXPECT_EQ(env.dci_.set_connected_history(), (std::vector<bool>{true, false, true}));
  });
}

TEST_F(UsbVirtualBusTest, ConnectWhileDisablingRejectedTest) {
  EnableAndConnect();

  // 1. Stall RemoveDevice so Disable()'s disconnect stays in flight.
  driver_test().RunInEnvironmentTypeContext(
      [](TestEnvironment& env) { env.usb_bus_.set_stall_remove_device(true); });

  bool disable_done = false;
  virtual_bus()->Disable().Then(
      [&](fidl::WireUnownedResult<fuchsia_hardware_usb_virtual_bus::Bus::Disable>& result) {
        ASSERT_TRUE(result.ok());
        ASSERT_EQ(result->status, ZX_OK);
        disable_done = true;
      });

  driver_test().runtime().RunUntil([&]() {
    return driver_test().RunInEnvironmentTypeContext<bool>(
        [](TestEnvironment& env) { return env.usb_bus_.has_saved_remove_device_completer(); });
  });

  // 2. Trigger OnStartDci while Disable() is in progress. It must not queue a reconnect after
  // Disable() completes.
  ASSERT_EQ(ManualOnStartDci(), ZX_OK);

  // 3. Unblock RemoveDevice and wait for Disable() to complete.
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.usb_bus_.set_stall_remove_device(false);
    env.usb_bus_.signal_remove_device();
  });

  driver_test().runtime().RunUntil([&]() { return disable_done; });
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnected);
}

TEST_F(UsbVirtualBusTest, ConnectHciErrorTeardownTest) {
  Enable();
  ASSERT_EQ(ManualOnStartDci(), ZX_OK);
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnected);

  // 1. Simulate an error in HCI AddDevice.
  driver_test().RunInEnvironmentTypeContext(
      [](TestEnvironment& env) { env.usb_bus_.set_add_device_status(ZX_ERR_INTERNAL); });

  // 2. Trigger connect. Connect should fail with the HCI error and roll back DCI SetConnected.
  auto connect_result_fidl = virtual_bus().sync()->Connect();
  ASSERT_TRUE(connect_result_fidl.ok());
  ASSERT_EQ(connect_result_fidl->status, ZX_ERR_INTERNAL);

  // Verify rollback of both bus state and DCI connected state.
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnected);
  driver_test().RunInEnvironmentTypeContext(
      [](TestEnvironment& env) { EXPECT_FALSE(env.dci_.connected()); });

  // 3. Subsequent connect should work once the HCI error clears.
  driver_test().RunInEnvironmentTypeContext(
      [](TestEnvironment& env) { env.usb_bus_.set_add_device_status(ZX_OK); });

  auto second_connect = virtual_bus().sync()->Connect();
  ASSERT_TRUE(second_connect.ok());
  ASSERT_EQ(second_connect->status, ZX_OK);
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kConnected);
  driver_test().RunInEnvironmentTypeContext(
      [](TestEnvironment& env) { EXPECT_TRUE(env.dci_.connected()); });
}

TEST_F(UsbVirtualBusTest, UninitializedErrorTest) {
  // Bus is NOT enabled, so host_ and device_ are null.
  auto connect_result = virtual_bus().sync()->Connect();
  ASSERT_TRUE(connect_result.ok());
  ASSERT_EQ(connect_result->status, ZX_ERR_BAD_STATE);

  auto disconnect_result = virtual_bus().sync()->Disconnect();
  ASSERT_TRUE(disconnect_result.ok());
  ASSERT_EQ(disconnect_result->status, ZX_ERR_BAD_STATE);
}

TEST_F(UsbVirtualBusTest, IdempotentSimulationTest) {
  EnableAndConnect();

  // Connect while already connected should return OK.
  auto connect_result = virtual_bus().sync()->Connect();
  ASSERT_TRUE(connect_result.ok());
  ASSERT_EQ(connect_result->status, ZX_OK);

  auto disconnect_result = virtual_bus().sync()->Disconnect();
  ASSERT_TRUE(disconnect_result.ok());
  ASSERT_EQ(disconnect_result->status, ZX_OK);

  // Disconnect while already disconnected should return OK.
  auto second_disconnect = virtual_bus().sync()->Disconnect();
  ASSERT_TRUE(second_disconnect.ok());
  ASSERT_EQ(second_disconnect->status, ZX_OK);
}

TEST_F(UsbVirtualBusTest, DciSetConnectedErrorTest) {
  Enable();
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnected);

  // 1. Simulate an error in DCI SetConnected.
  driver_test().RunInEnvironmentTypeContext(
      [](TestEnvironment& env) { env.dci_.set_set_connected_status(ZX_ERR_NOT_SUPPORTED); });

  // 2. Start DCI, then connect the cable to trigger DciSetConnected() and verify rollback.
  EXPECT_EQ(ManualOnStartDci(), ZX_OK);
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnected);

  auto connect_result = virtual_bus().sync()->Connect();
  ASSERT_TRUE(connect_result.ok());
  ASSERT_EQ(connect_result->status, ZX_ERR_INTERNAL);
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kDisconnected);

  // 3. Subsequent connect should work once DCI SetConnected succeeds.
  driver_test().RunInEnvironmentTypeContext(
      [](TestEnvironment& env) { env.dci_.set_set_connected_status(ZX_OK); });

  auto retry_result = virtual_bus().sync()->Connect();
  ASSERT_TRUE(retry_result.ok());
  ASSERT_EQ(retry_result->status, ZX_OK);
  ASSERT_EQ(GetState(), UsbVirtualBus::ConnectedState::kConnected);
}

TEST_F(UsbVirtualBusTest, DisconnectErrorPropagationTest) {
  EnableAndConnect();

  driver_test().RunInEnvironmentTypeContext(
      [](TestEnvironment& env) { env.usb_bus_.set_remove_device_status(ZX_ERR_INTERNAL); });

  auto disconnect_result = virtual_bus().sync()->Disconnect();
  ASSERT_TRUE(disconnect_result.ok());
  // The error should be propagated from RemoveDevice.
  ASSERT_EQ(disconnect_result->status, ZX_ERR_INTERNAL);
}

TEST_F(UsbVirtualBusTest, FidlControlRequestTest) {
  EnableAndConnect();

  fidl::SyncClient<fendpoint::Endpoint> ep_client(
      ConnectToEndpoint<fhci::UsbHciService>(static_cast<uint8_t>(0)));
  EndpointHandler event_handler;

  // VMO data transfer
  {
    auto data_ptr = RegisterVmo(ep_client, sizeof(usb_device_descriptor_t));
    ASSERT_TRUE(data_ptr.is_ok());

    std::vector<frequest::Request> requests;
    std::vector<frequest::BufferRegion> buffer;
    buffer.emplace_back().vmo_id(1).offset(0).size(sizeof(usb_device_descriptor_t));
    requests.emplace_back(std::move(
        frequest::Request()
            .information(frequest::RequestInfo::WithControl(frequest::ControlRequestInfo().setup(
                fdescriptor::UsbSetup()
                    .bm_request_type(kStandardDeviceIn)
                    .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor))
                    .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
                    .w_index(0)
                    .w_length(sizeof(usb_device_descriptor_t)))))
            .data(std::move(buffer))));

    driver_test().RunInEnvironmentTypeContext(
        [](TestEnvironment& env) { return env.dci_.ExpectControl(); });
    ASSERT_TRUE(ep_client->QueueRequests(std::move(requests)).is_ok());

    event_handler.ExpectOnCompletion(
        EndpointHandler::ExpectOnCompletionVmo(sizeof(usb_device_descriptor_t), *data_ptr));
    ASSERT_TRUE(ep_client.HandleOneEvent(event_handler).ok());
  }
}

TEST_F(UsbVirtualBusTest, FidlOutRequestTest) {
  EnableAndConnect();

  const uint8_t kEpAddr = 1 | fidl::ToUnderlying(fdescriptor::EndpointDirection::kOut);
  fidl::SyncClient<fendpoint::Endpoint> host_ep(ConnectToEndpoint<fhci::UsbHciService>(kEpAddr));
  EndpointHandler host_event_handler;
  fidl::SyncClient<fendpoint::Endpoint> device_ep(ConnectToEndpoint<fdci::UsbDciService>(kEpAddr));
  EndpointHandler device_event_handler;

  static constexpr size_t kDataSize = 14;
  auto device_data = RegisterVmo(device_ep, kDataSize);
  ASSERT_TRUE(device_data.is_ok());

  {
    std::vector<frequest::Request> requests;
    std::vector<frequest::BufferRegion> buffer;
    buffer.emplace_back().vmo_id(1).offset(0).size(kDataSize);
    requests.emplace_back(
        std::move(frequest::Request()
                      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
                      .data(std::move(buffer))));

    ASSERT_TRUE(device_ep->QueueRequests(std::move(requests)).is_ok());
  }

  auto host_data = RegisterVmo(host_ep, kDataSize);
  ASSERT_TRUE(host_data.is_ok());
  for (size_t i = 0; i < kDataSize; i++) {
    (*host_data)[i] = static_cast<uint8_t>(i);
  }

  {
    std::vector<frequest::Request> requests;
    std::vector<frequest::BufferRegion> buffer;
    buffer.emplace_back().vmo_id(1).offset(0).size(kDataSize);
    requests.emplace_back(
        std::move(frequest::Request()
                      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
                      .data(std::move(buffer))));

    ASSERT_TRUE(host_ep->QueueRequests(std::move(requests)).is_ok());
  }

  host_event_handler.ExpectOnCompletion(EndpointHandler::ExpectOnCompletionVmo(kDataSize));
  ASSERT_TRUE(host_ep.HandleOneEvent(host_event_handler).ok());

  device_event_handler.ExpectOnCompletion(
      EndpointHandler::ExpectOnCompletionVmo(kDataSize, *device_data));
  ASSERT_TRUE(device_ep.HandleOneEvent(device_event_handler).ok());
}

TEST_F(UsbVirtualBusTest, FidlInRequestTest) {
  EnableAndConnect();

  const uint8_t kEpAddr = 2 | fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn);
  fidl::SyncClient<fendpoint::Endpoint> host_ep(ConnectToEndpoint<fhci::UsbHciService>(kEpAddr));
  EndpointHandler host_event_handler;
  fidl::SyncClient<fendpoint::Endpoint> device_ep(ConnectToEndpoint<fdci::UsbDciService>(kEpAddr));
  EndpointHandler device_event_handler;

  static constexpr size_t kDataSize = kMaxPacketSize;
  auto host_data = RegisterVmo(host_ep, kDataSize);
  ASSERT_TRUE(host_data.is_ok());
  {
    std::vector<frequest::Request> requests;
    std::vector<frequest::BufferRegion> buffer;
    buffer.emplace_back().vmo_id(1).offset(0).size(kDataSize);
    requests.emplace_back(
        std::move(frequest::Request()
                      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
                      .data(std::move(buffer))));

    ASSERT_TRUE(host_ep->QueueRequests(std::move(requests)).is_ok());
  }

  auto device_data = RegisterVmo(device_ep, kDataSize);
  ASSERT_TRUE(device_data.is_ok());
  for (size_t i = 0; i < kDataSize; i++) {
    (*device_data)[i] = static_cast<uint8_t>(i);
  }
  {
    std::vector<frequest::Request> requests;
    std::vector<frequest::BufferRegion> buffer;
    buffer.emplace_back().vmo_id(1).offset(0).size(kDataSize);
    requests.emplace_back(
        std::move(frequest::Request()
                      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
                      .data(std::move(buffer))));

    ASSERT_TRUE(device_ep->QueueRequests(std::move(requests)).is_ok());
  }

  host_event_handler.ExpectOnCompletion(
      EndpointHandler::ExpectOnCompletionVmo(kDataSize, *host_data));
  ASSERT_TRUE(host_ep.HandleOneEvent(host_event_handler).ok());

  device_event_handler.ExpectOnCompletion(
      EndpointHandler::ExpectOnCompletionVmo(kDataSize, nullptr));
  ASSERT_TRUE(device_ep.HandleOneEvent(device_event_handler).ok());
}

TEST_F(UsbVirtualBusTest, FidlOutRequestUnderflowTransferTest) {
  EnableAndConnect();

  const uint8_t kEpAddr = 1 | fidl::ToUnderlying(fdescriptor::EndpointDirection::kOut);
  fidl::SyncClient<fendpoint::Endpoint> host_ep(ConnectToEndpoint<fhci::UsbHciService>(kEpAddr));
  EndpointHandler host_event_handler;
  fidl::SyncClient<fendpoint::Endpoint> device_ep(ConnectToEndpoint<fdci::UsbDciService>(kEpAddr));
  EndpointHandler device_event_handler;

  static constexpr size_t kDeviceDataSize = 14;
  static constexpr size_t kHostDataSize = 12;
  auto device_data = RegisterVmo(device_ep, kDeviceDataSize);
  ASSERT_TRUE(device_data.is_ok());

  {
    std::vector<frequest::Request> requests;
    std::vector<frequest::BufferRegion> buffer;
    buffer.emplace_back().vmo_id(1).offset(0).size(kDeviceDataSize);
    requests.emplace_back(
        std::move(frequest::Request()
                      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
                      .data(std::move(buffer))));

    ASSERT_TRUE(device_ep->QueueRequests(std::move(requests)).is_ok());
  }

  auto host_data = RegisterVmo(host_ep, kHostDataSize);
  ASSERT_TRUE(host_data.is_ok());
  for (size_t i = 0; i < kHostDataSize; i++) {
    (*host_data)[i] = static_cast<uint8_t>(i);
  }

  {
    std::vector<frequest::Request> requests;
    std::vector<frequest::BufferRegion> buffer;
    buffer.emplace_back().vmo_id(1).offset(0).size(kHostDataSize);
    requests.emplace_back(
        std::move(frequest::Request()
                      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
                      .data(std::move(buffer))));

    ASSERT_TRUE(host_ep->QueueRequests(std::move(requests)).is_ok());
  }

  host_event_handler.ExpectOnCompletion(EndpointHandler::ExpectOnCompletionVmo(kHostDataSize));
  ASSERT_TRUE(host_ep.HandleOneEvent(host_event_handler).ok());

  device_event_handler.ExpectOnCompletion(
      EndpointHandler::ExpectOnCompletionVmo(kHostDataSize, *device_data));
  ASSERT_TRUE(device_ep.HandleOneEvent(device_event_handler).ok());
}

TEST_F(UsbVirtualBusTest, FidlInRequestShortTransferTest) {
  EnableAndConnect();

  const uint8_t kEpAddr = 2 | fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn);
  fidl::SyncClient<fendpoint::Endpoint> host_ep(ConnectToEndpoint<fhci::UsbHciService>(kEpAddr));
  EndpointHandler host_event_handler;
  fidl::SyncClient<fendpoint::Endpoint> device_ep(ConnectToEndpoint<fdci::UsbDciService>(kEpAddr));
  EndpointHandler device_event_handler;

  static constexpr size_t kHostDataSize = 18;
  static constexpr size_t kDeviceDataSize = 14;

  auto host_data = RegisterVmo(host_ep, kHostDataSize);
  ASSERT_TRUE(host_data.is_ok());
  {
    std::vector<frequest::Request> requests;
    std::vector<frequest::BufferRegion> buffer;
    buffer.emplace_back().vmo_id(1).offset(0).size(kHostDataSize);
    requests.emplace_back(
        std::move(frequest::Request()
                      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
                      .data(std::move(buffer))));

    ASSERT_TRUE(host_ep->QueueRequests(std::move(requests)).is_ok());
  }

  auto device_data = RegisterVmo(device_ep, kDeviceDataSize);
  ASSERT_TRUE(device_data.is_ok());
  for (size_t i = 0; i < kDeviceDataSize; i++) {
    (*device_data)[i] = static_cast<uint8_t>(i);
  }
  {
    std::vector<frequest::Request> requests;
    std::vector<frequest::BufferRegion> buffer;
    buffer.emplace_back().vmo_id(1).offset(0).size(kDeviceDataSize);
    requests.emplace_back(
        std::move(frequest::Request()
                      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
                      .data(std::move(buffer))));

    ASSERT_TRUE(device_ep->QueueRequests(std::move(requests)).is_ok());
  }

  host_event_handler.ExpectOnCompletion(
      EndpointHandler::ExpectOnCompletionVmo(kDeviceDataSize, *host_data));
  ASSERT_TRUE(host_ep.HandleOneEvent(host_event_handler).ok());

  device_event_handler.ExpectOnCompletion(
      EndpointHandler::ExpectOnCompletionVmo(kDeviceDataSize, nullptr));
  ASSERT_TRUE(device_ep.HandleOneEvent(device_event_handler).ok());
}

TEST_F(UsbVirtualBusTest, FidlInRequestOverrunTest) {
  EnableAndConnect();

  const uint8_t kEpAddr = 2 | fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn);
  fidl::SyncClient<fendpoint::Endpoint> host_ep(ConnectToEndpoint<fhci::UsbHciService>(kEpAddr));
  EndpointHandler host_event_handler;
  fidl::SyncClient<fendpoint::Endpoint> device_ep(ConnectToEndpoint<fdci::UsbDciService>(kEpAddr));
  EndpointHandler device_event_handler;

  static constexpr size_t kHostDataSize = 14;
  static constexpr size_t kDeviceDataSize = 15;

  auto host_data = RegisterVmo(host_ep, kHostDataSize);
  ASSERT_TRUE(host_data.is_ok());
  {
    std::vector<frequest::Request> requests;
    std::vector<frequest::BufferRegion> buffer;
    buffer.emplace_back().vmo_id(1).offset(0).size(kHostDataSize);
    requests.emplace_back(
        std::move(frequest::Request()
                      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
                      .data(std::move(buffer))));

    ASSERT_TRUE(host_ep->QueueRequests(std::move(requests)).is_ok());
  }

  auto device_data = RegisterVmo(device_ep, kDeviceDataSize);
  ASSERT_TRUE(device_data.is_ok());
  for (size_t i = 0; i < kDeviceDataSize; i++) {
    (*device_data)[i] = static_cast<uint8_t>(i);
  }
  {
    std::vector<frequest::Request> requests;
    std::vector<frequest::BufferRegion> buffer;
    buffer.emplace_back().vmo_id(1).offset(0).size(kDeviceDataSize);
    requests.emplace_back(
        std::move(frequest::Request()
                      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
                      .data(std::move(buffer))));

    ASSERT_TRUE(device_ep->QueueRequests(std::move(requests)).is_ok());
  }

  auto expect_overrun = [](fidl::Event<fendpoint::Endpoint::OnCompletion>& event) {
    ASSERT_EQ(event.completion().size(), 1UL);
    ASSERT_EQ(event.completion()[0].status(), ZX_ERR_IO_OVERRUN);
    ASSERT_EQ(event.completion()[0].transfer_size(), 0);
  };

  host_event_handler.ExpectOnCompletion(expect_overrun);
  ASSERT_TRUE(host_ep.HandleOneEvent(host_event_handler).ok());

  device_event_handler.ExpectOnCompletion(expect_overrun);
  ASSERT_TRUE(device_ep.HandleOneEvent(device_event_handler).ok());
}

TEST_F(UsbVirtualBusTest, FidlOutRequestMultipleDeviceRequestsTest) {
  EnableAndConnect();

  const uint8_t kEpAddr = 1 | fidl::ToUnderlying(fdescriptor::EndpointDirection::kOut);
  fidl::SyncClient<fendpoint::Endpoint> host_ep(ConnectToEndpoint<fhci::UsbHciService>(kEpAddr));
  EndpointHandler host_event_handler;
  fidl::SyncClient<fendpoint::Endpoint> device_ep(ConnectToEndpoint<fdci::UsbDciService>(kEpAddr));
  EndpointHandler device_event_handler;

  static constexpr size_t kHostDataSize = kMaxPacketSize + 5;
  static constexpr size_t kDeviceDataSize = kMaxPacketSize;

  auto host_data = RegisterVmo(host_ep, kHostDataSize);
  ASSERT_TRUE(host_data.is_ok());
  for (size_t i = 0; i < kHostDataSize; i++) {
    (*host_data)[i] = static_cast<uint8_t>(i);
  }

  {
    std::vector<frequest::Request> requests;
    std::vector<frequest::BufferRegion> buffer;
    buffer.emplace_back().vmo_id(1).offset(0).size(kHostDataSize);
    requests.emplace_back(
        std::move(frequest::Request()
                      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
                      .data(std::move(buffer))));
    ASSERT_TRUE(host_ep->QueueRequests(std::move(requests)).is_ok());
  }

  auto device_data1 = RegisterVmo(device_ep, kDeviceDataSize, 1);
  ASSERT_TRUE(device_data1.is_ok());
  auto device_data2 = RegisterVmo(device_ep, kDeviceDataSize, 2);
  ASSERT_TRUE(device_data2.is_ok());

  device_event_handler.ExpectOnCompletion(
      EndpointHandler::ExpectOnCompletionVmo(kDeviceDataSize, nullptr));
  device_event_handler.ExpectOnCompletion(EndpointHandler::ExpectOnCompletionVmo(5, nullptr));
  for (size_t i = 0; i < 2; i++) {
    std::vector<frequest::Request> requests;
    std::vector<frequest::BufferRegion> buffer;
    buffer.emplace_back().vmo_id(i + 1).offset(0).size(kDeviceDataSize);
    requests.emplace_back(
        std::move(frequest::Request()
                      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
                      .data(std::move(buffer))));
    ASSERT_TRUE(device_ep->QueueRequests(std::move(requests)).is_ok());

    ASSERT_TRUE(device_ep.HandleOneEvent(device_event_handler).ok());
  }

  host_event_handler.ExpectOnCompletion(EndpointHandler::ExpectOnCompletionVmo(kHostDataSize));
  ASSERT_TRUE(host_ep.HandleOneEvent(host_event_handler).ok());

  // Verify data
  for (size_t i = 0; i < kDeviceDataSize; i++) {
    ASSERT_EQ((*device_data1)[i], static_cast<uint8_t>(i));
  }
  for (size_t i = 0; i < 5; i++) {
    ASSERT_EQ((*device_data2)[i], static_cast<uint8_t>(i + kDeviceDataSize));
  }
}

TEST_F(UsbVirtualBusTest, FidlInRequestMultipleDeviceRequestsTest) {
  EnableAndConnect();

  const uint8_t kEpAddr = 2 | fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn);
  fidl::SyncClient<fendpoint::Endpoint> host_ep(ConnectToEndpoint<fhci::UsbHciService>(kEpAddr));
  EndpointHandler host_event_handler;
  fidl::SyncClient<fendpoint::Endpoint> device_ep(ConnectToEndpoint<fdci::UsbDciService>(kEpAddr));
  EndpointHandler device_event_handler;

  static constexpr size_t kHostDataSize = kMaxPacketSize + 5;
  static constexpr size_t kDeviceDataSize = kMaxPacketSize;

  auto host_data = RegisterVmo(host_ep, kHostDataSize);
  ASSERT_TRUE(host_data.is_ok());
  {
    std::vector<frequest::Request> requests;
    std::vector<frequest::BufferRegion> buffer;
    buffer.emplace_back().vmo_id(1).offset(0).size(kHostDataSize);
    requests.emplace_back(
        std::move(frequest::Request()
                      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
                      .data(std::move(buffer))));
    ASSERT_TRUE(host_ep->QueueRequests(std::move(requests)).is_ok());
  }

  size_t kDataTransferSize[] = {kDeviceDataSize, 5};
  auto device_data1 = RegisterVmo(device_ep, kDeviceDataSize, 1);
  ASSERT_TRUE(device_data1.is_ok());
  auto device_data2 = RegisterVmo(device_ep, 5, 2);
  ASSERT_TRUE(device_data2.is_ok());

  for (size_t j = 0; j < kDeviceDataSize; j++) {
    (*device_data1)[j] = static_cast<uint8_t>(j);
  }
  for (size_t j = 0; j < 5; j++) {
    (*device_data2)[j] = static_cast<uint8_t>(kDeviceDataSize + j);
  }

  for (size_t i = 0; i < 2; i++) {
    std::vector<frequest::Request> requests;
    std::vector<frequest::BufferRegion> buffer;
    buffer.emplace_back().vmo_id(i + 1).offset(0).size(kDataTransferSize[i]);
    requests.emplace_back(
        std::move(frequest::Request()
                      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
                      .data(std::move(buffer))));
    ASSERT_TRUE(device_ep->QueueRequests(std::move(requests)).is_ok());

    device_event_handler.ExpectOnCompletion(
        EndpointHandler::ExpectOnCompletionVmo(kDataTransferSize[i], nullptr));
    ASSERT_TRUE(device_ep.HandleOneEvent(device_event_handler).ok());
  }

  host_event_handler.ExpectOnCompletion(
      EndpointHandler::ExpectOnCompletionVmo(kHostDataSize, *host_data));
  ASSERT_TRUE(host_ep.HandleOneEvent(host_event_handler).ok());
}

TEST_F(UsbVirtualBusTest, QueueControlRequestBeforeConnectTest) {
  auto enable_result = virtual_bus().sync()->Enable();
  ASSERT_TRUE(enable_result.ok());
  ASSERT_EQ(enable_result->status, ZX_OK);

  fidl::SyncClient<fendpoint::Endpoint> ep_client(
      ConnectToEndpoint<fhci::UsbHciService>(static_cast<uint8_t>(0)));
  EndpointHandler event_handler;

  {
    std::vector<frequest::Request> requests;
    requests.emplace_back(std::move(frequest::Request().information(
        frequest::RequestInfo::WithControl(frequest::ControlRequestInfo().setup(
            fdescriptor::UsbSetup()
                .bm_request_type(kStandardDeviceIn)
                .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor))
                .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
                .w_index(0)
                .w_length(sizeof(usb_device_descriptor_t)))))));

    ASSERT_TRUE(ep_client->QueueRequests(std::move(requests)).is_ok());
  }

  event_handler.ExpectOnCompletion([](fidl::Event<fendpoint::Endpoint::OnCompletion>& event) {
    ASSERT_EQ(event.completion().size(), 1UL);
    ASSERT_EQ(event.completion()[0].status(), ZX_ERR_IO_NOT_PRESENT);
    ASSERT_EQ(event.completion()[0].transfer_size(), 0);
  });
  ASSERT_TRUE(ep_client.HandleOneEvent(event_handler).ok());
}

TEST_F(UsbVirtualBusTest, QueueNormalRequestBeforeConnectedTest) {
  auto enable_result = virtual_bus().sync()->Enable();
  ASSERT_TRUE(enable_result.ok());
  ASSERT_EQ(enable_result->status, ZX_OK);

  const uint8_t kEpAddr = 2 | fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn);
  fidl::SyncClient<fendpoint::Endpoint> ep_client(ConnectToEndpoint<fhci::UsbHciService>(kEpAddr));
  EndpointHandler event_handler;

  static constexpr size_t kDataSize = 14;
  ASSERT_TRUE(RegisterVmo(ep_client, kDataSize).is_ok());
  {
    std::vector<frequest::Request> requests;
    std::vector<frequest::BufferRegion> buffer;
    buffer.emplace_back().vmo_id(1).offset(0).size(kDataSize);
    requests.emplace_back(
        std::move(frequest::Request()
                      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
                      .data(std::move(buffer))));

    ASSERT_TRUE(ep_client->QueueRequests(std::move(requests)).is_ok());
  }

  event_handler.ExpectOnCompletion([](fidl::Event<fendpoint::Endpoint::OnCompletion>& event) {
    ASSERT_EQ(event.completion().size(), 1UL);
    ASSERT_EQ(event.completion()[0].status(), ZX_ERR_IO_NOT_PRESENT);
    ASSERT_EQ(event.completion()[0].transfer_size(), 0);
  });
  ASSERT_TRUE(ep_client.HandleOneEvent(event_handler).ok());
}

TEST_F(UsbVirtualBusTest, UnexpectedDisconnectDuringControlTest) {
  EnableAndConnect();

  fidl::SyncClient<fendpoint::Endpoint> ep_client(
      ConnectToEndpoint<fhci::UsbHciService>(static_cast<uint8_t>(0)));
  EndpointHandler event_handler;

  {
    std::vector<frequest::Request> requests;
    requests.emplace_back(std::move(frequest::Request().information(
        frequest::RequestInfo::WithControl(frequest::ControlRequestInfo().setup(
            fdescriptor::UsbSetup()
                .bm_request_type(kStandardDeviceIn)
                .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor))
                .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
                .w_index(0)
                .w_length(sizeof(usb_device_descriptor_t)))))));

    ASSERT_TRUE(ep_client->QueueRequests(std::move(requests)).is_ok());
  }

  libsync::Completion* wait;
  driver_test().RunInEnvironmentTypeContext(
      [&wait](TestEnvironment& env) { wait = &env.dci_.wait_for_control(); });
  wait->Wait();

  auto result = virtual_bus().sync()->Disconnect();
  ASSERT_TRUE(result.ok());
  ASSERT_EQ(result->status, ZX_OK);

  event_handler.ExpectOnCompletion([](fidl::Event<fendpoint::Endpoint::OnCompletion>& event) {
    ASSERT_EQ(event.completion().size(), 1UL);
    ASSERT_EQ(event.completion()[0].status(), ZX_ERR_IO_NOT_PRESENT);
    ASSERT_EQ(event.completion()[0].transfer_size(), 0);
  });
  ASSERT_TRUE(ep_client.HandleOneEvent(event_handler).ok());
}

TEST_F(UsbVirtualBusTest, UnexpectedDisconnectDuringHostNormalTest) {
  EnableAndConnect();

  const uint8_t kEpAddr = 2 | fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn);
  fidl::SyncClient<fendpoint::Endpoint> ep_client(ConnectToEndpoint<fhci::UsbHciService>(kEpAddr));
  EndpointHandler event_handler;

  static constexpr size_t kDataSize = 14;
  ASSERT_TRUE(RegisterVmo(ep_client, kDataSize).is_ok());
  {
    std::vector<frequest::Request> requests;
    std::vector<frequest::BufferRegion> buffer;
    buffer.emplace_back().vmo_id(1).offset(0).size(kDataSize);
    requests.emplace_back(
        std::move(frequest::Request()
                      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
                      .data(std::move(buffer))));

    ASSERT_TRUE(ep_client->QueueRequests(std::move(requests)).is_ok());
  }
  // Ensure that QueueRequests has finished.
  ep_client->GetInfo();

  auto result = virtual_bus().sync()->Disconnect();
  ASSERT_TRUE(result.ok());
  ASSERT_EQ(result->status, ZX_OK);

  event_handler.ExpectOnCompletion([](fidl::Event<fendpoint::Endpoint::OnCompletion>& event) {
    ASSERT_EQ(event.completion().size(), 1UL);
    ASSERT_EQ(event.completion()[0].status(), ZX_ERR_IO_NOT_PRESENT);
    ASSERT_EQ(event.completion()[0].transfer_size(), 0);
  });
  ASSERT_TRUE(ep_client.HandleOneEvent(event_handler).ok());
}

TEST_F(UsbVirtualBusTest, UnexpectedDisconnectDuringDeviceNormalTest) {
  EnableAndConnect();

  const uint8_t kEpAddr = 2 | fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn);
  fidl::SyncClient<fendpoint::Endpoint> ep_client(ConnectToEndpoint<fdci::UsbDciService>(kEpAddr));
  EndpointHandler event_handler;

  static constexpr size_t kDataSize = 14;
  ASSERT_TRUE(RegisterVmo(ep_client, kDataSize).is_ok());
  {
    std::vector<frequest::Request> requests;
    std::vector<frequest::BufferRegion> buffer;
    buffer.emplace_back().vmo_id(1).offset(0).size(kDataSize);
    requests.emplace_back(
        std::move(frequest::Request()
                      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
                      .data(std::move(buffer))));

    ASSERT_TRUE(ep_client->QueueRequests(std::move(requests)).is_ok());
  }
  // Ensure that QueueRequests has finished.
  ep_client->GetInfo();

  auto result = virtual_bus().sync()->Disconnect();
  ASSERT_TRUE(result.ok());
  ASSERT_EQ(result->status, ZX_OK);

  event_handler.ExpectOnCompletion([](fidl::Event<fendpoint::Endpoint::OnCompletion>& event) {
    ASSERT_EQ(event.completion().size(), 1UL);
    ASSERT_EQ(event.completion()[0].status(), ZX_ERR_IO_NOT_PRESENT);
    ASSERT_EQ(event.completion()[0].transfer_size(), 0);
  });
  ASSERT_TRUE(ep_client.HandleOneEvent(event_handler).ok());
}

TEST_F(UsbVirtualBusTest, GetHardwareInfo) {
  Enable();
  auto dci_client = driver_test().Connect<fdci::UsbDciService::Device>();
  ASSERT_TRUE(dci_client.is_ok());
  fidl::SyncClient dci(std::move(*dci_client));

  auto result = dci->GetHardwareInfo();
  ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();

  auto& info = result->info();
  ASSERT_TRUE(info.endpoints().has_value());
  // 15 OUT + 15 IN = 30 endpoints
  ASSERT_EQ(info.endpoints()->size(), 30u);
  EXPECT_FALSE(info.supports_dynamic_ep_sizing().value_or(true));

  // Verify first OUT endpoint (0x01)
  EXPECT_EQ(info.endpoints()->at(0).ep_address(), 0x01);
  ASSERT_TRUE(info.endpoints()->at(0).supported_types().has_value());
  EXPECT_EQ(info.endpoints()->at(0).supported_types()->size(), 3u);
  EXPECT_EQ(info.endpoints()->at(0).supported_types()->at(0).endpoint_type(),
            fdescriptor::EndpointType::kBulk);
  EXPECT_EQ(info.endpoints()->at(0).supported_types()->at(0).max_packet_size_limit(), 65535u);

  // Verify first IN endpoint (0x81) at index 15
  EXPECT_EQ(info.endpoints()->at(15).ep_address(), 0x81);
  ASSERT_TRUE(info.endpoints()->at(15).supported_types().has_value());
  EXPECT_EQ(info.endpoints()->at(15).supported_types()->size(), 3u);
  EXPECT_EQ(info.endpoints()->at(15).supported_types()->at(0).endpoint_type(),
            fdescriptor::EndpointType::kBulk);
  EXPECT_EQ(info.endpoints()->at(15).supported_types()->at(0).max_packet_size_limit(), 65535u);
}

TEST_F(UsbVirtualBusTest, EndpointBufferValidationAndOffsetTest) {
  EnableAndConnect();

  const uint8_t kOutEp = 1u | fidl::ToUnderlying(fdescriptor::EndpointDirection::kOut);
  fidl::SyncClient<fendpoint::Endpoint> dev_ep(ConnectToEndpoint<fdci::UsbDciService>(kOutEp));
  fidl::SyncClient<fendpoint::Endpoint> host_ep(ConnectToEndpoint<fhci::UsbHciService>(kOutEp));
  EndpointHandler dev_handler;
  EndpointHandler host_handler;

  auto dev_ptr = RegisterVmo(dev_ep, 4096, 1);
  ASSERT_TRUE(dev_ptr.is_ok());
  auto host_ptr = RegisterVmo(host_ep, 4096, 1);
  ASSERT_TRUE(host_ptr.is_ok());

  // Out-of-bounds VMO offset + size is rejected with ZX_ERR_OUT_OF_RANGE.
  {
    std::vector<frequest::BufferRegion> bad_buffer;
    bad_buffer.emplace_back().vmo_id(1).offset(4096).size(16);
    std::vector<frequest::Request> bad_requests;
    bad_requests.emplace_back(
        std::move(frequest::Request()
                      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
                      .data(std::move(bad_buffer))));
    ASSERT_TRUE(dev_ep->QueueRequests(std::move(bad_requests)).is_ok());

    dev_handler.ExpectOnCompletion([](fidl::Event<fendpoint::Endpoint::OnCompletion>& event) {
      ASSERT_EQ(event.completion().size(), 1UL);
      EXPECT_EQ(event.completion()[0].status(), ZX_ERR_OUT_OF_RANGE);
    });
    ASSERT_TRUE(dev_ep.HandleOneEvent(dev_handler).ok());
  }

  // Wrapping offset + size overflow is rejected with ZX_ERR_OUT_OF_RANGE.
  {
    std::vector<frequest::BufferRegion> overflow_buffer;
    overflow_buffer.emplace_back()
        .vmo_id(1)
        .offset(std::numeric_limits<uint64_t>::max() - 8)
        .size(16);
    std::vector<frequest::Request> overflow_requests;
    overflow_requests.emplace_back(
        std::move(frequest::Request()
                      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
                      .data(std::move(overflow_buffer))));
    ASSERT_TRUE(dev_ep->QueueRequests(std::move(overflow_requests)).is_ok());

    dev_handler.ExpectOnCompletion([](fidl::Event<fendpoint::Endpoint::OnCompletion>& event) {
      ASSERT_EQ(event.completion().size(), 1UL);
      EXPECT_EQ(event.completion()[0].status(), ZX_ERR_OUT_OF_RANGE);
    });
    ASSERT_TRUE(dev_ep.HandleOneEvent(dev_handler).ok());
  }

  // Multi-region requests are rejected with ZX_ERR_NOT_SUPPORTED.
  {
    std::vector<frequest::BufferRegion> multi_buffer;
    multi_buffer.emplace_back().vmo_id(1).offset(0).size(8);
    multi_buffer.emplace_back().vmo_id(1).offset(8).size(8);
    std::vector<frequest::Request> multi_requests;
    multi_requests.emplace_back(
        std::move(frequest::Request()
                      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
                      .data(std::move(multi_buffer))));
    ASSERT_TRUE(dev_ep->QueueRequests(std::move(multi_requests)).is_ok());

    dev_handler.ExpectOnCompletion([](fidl::Event<fendpoint::Endpoint::OnCompletion>& event) {
      ASSERT_EQ(event.completion().size(), 1UL);
      EXPECT_EQ(event.completion()[0].status(), ZX_ERR_NOT_SUPPORTED);
      EXPECT_EQ(event.completion()[0].transfer_size(), 0u);
    });
    ASSERT_TRUE(dev_ep.HandleOneEvent(dev_handler).ok());
  }

  // A non-zero region offset places the data at that offset inside the registered VMO.
  {
    constexpr size_t kOffset = 512;
    for (size_t i = 0; i < kMaxPacketSize; ++i) {
      (*host_ptr)[i] = static_cast<uint8_t>(i);
    }
    std::vector<frequest::BufferRegion> host_buf;
    host_buf.emplace_back().vmo_id(1).offset(0).size(kMaxPacketSize);
    std::vector<frequest::Request> host_reqs;
    host_reqs.emplace_back(
        std::move(frequest::Request()
                      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
                      .data(std::move(host_buf))));
    ASSERT_TRUE(host_ep->QueueRequests(std::move(host_reqs)).is_ok());

    std::vector<frequest::BufferRegion> dev_buf;
    dev_buf.emplace_back().vmo_id(1).offset(kOffset).size(kMaxPacketSize);
    std::vector<frequest::Request> dev_reqs;
    dev_reqs.emplace_back(
        std::move(frequest::Request()
                      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
                      .data(std::move(dev_buf))));
    ASSERT_TRUE(dev_ep->QueueRequests(std::move(dev_reqs)).is_ok());

    host_handler.ExpectOnCompletion(EndpointHandler::ExpectOnCompletionVmo(kMaxPacketSize));
    dev_handler.ExpectOnCompletion(EndpointHandler::ExpectOnCompletionVmo(kMaxPacketSize));
    ASSERT_TRUE(host_ep.HandleOneEvent(host_handler).ok());
    ASSERT_TRUE(dev_ep.HandleOneEvent(dev_handler).ok());
    for (size_t i = 0; i < kMaxPacketSize; ++i) {
      EXPECT_EQ((*dev_ptr)[kOffset + i], static_cast<uint8_t>(i));
    }
  }

  // A zero-length transfer completes cleanly.
  {
    std::vector<frequest::BufferRegion> host_buf;
    host_buf.emplace_back().vmo_id(1).offset(0).size(0);
    std::vector<frequest::Request> host_reqs;
    host_reqs.emplace_back(
        std::move(frequest::Request()
                      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
                      .data(std::move(host_buf))));
    ASSERT_TRUE(host_ep->QueueRequests(std::move(host_reqs)).is_ok());

    std::vector<frequest::BufferRegion> dev_buf;
    dev_buf.emplace_back().vmo_id(1).offset(0).size(0);
    std::vector<frequest::Request> dev_reqs;
    dev_reqs.emplace_back(
        std::move(frequest::Request()
                      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
                      .data(std::move(dev_buf))));
    ASSERT_TRUE(dev_ep->QueueRequests(std::move(dev_reqs)).is_ok());

    host_handler.ExpectOnCompletion(EndpointHandler::ExpectOnCompletionVmo(0));
    dev_handler.ExpectOnCompletion(EndpointHandler::ExpectOnCompletionVmo(0));
    ASSERT_TRUE(host_ep.HandleOneEvent(host_handler).ok());
    ASSERT_TRUE(dev_ep.HandleOneEvent(dev_handler).ok());
  }
}

// Verifies that a zero-length control OUT request with no data buffer completes with ZX_OK.
TEST_F(UsbVirtualBusTest, FidlControlZeroLengthOutTest) {
  EnableAndConnect();

  fidl::SyncClient<fendpoint::Endpoint> ep_client(
      ConnectToEndpoint<fhci::UsbHciService>(static_cast<uint8_t>(0)));
  EndpointHandler event_handler;

  std::vector<frequest::Request> requests;
  requests.emplace_back(std::move(frequest::Request().information(
      frequest::RequestInfo::WithControl(frequest::ControlRequestInfo().setup(
          fdescriptor::UsbSetup()
              .bm_request_type(kStandardDeviceOut)
              .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration))
              .w_value(1)
              .w_index(0)
              .w_length(0))))));

  driver_test().RunInEnvironmentTypeContext(
      [](TestEnvironment& env) { return env.dci_.ExpectControl(); });
  ASSERT_TRUE(ep_client->QueueRequests(std::move(requests)).is_ok());

  event_handler.ExpectOnCompletion([](fidl::Event<fendpoint::Endpoint::OnCompletion>& event) {
    ASSERT_EQ(event.completion().size(), 1UL);
    EXPECT_EQ(event.completion()[0].status(), ZX_OK);
    EXPECT_EQ(event.completion()[0].transfer_size(), 0UL);
  });
  ASSERT_TRUE(ep_client.HandleOneEvent(event_handler).ok());
}

// Verifies that a control request missing its setup packet fails with ZX_ERR_INVALID_ARGS.
TEST_F(UsbVirtualBusTest, FidlControlMissingSetupTest) {
  EnableAndConnect();

  fidl::SyncClient<fendpoint::Endpoint> ep_client(
      ConnectToEndpoint<fhci::UsbHciService>(static_cast<uint8_t>(0)));
  EndpointHandler event_handler;

  std::vector<frequest::Request> requests;
  requests.emplace_back(
      std::move(frequest::Request().information(frequest::RequestInfo::WithBulk({}))));
  ASSERT_TRUE(ep_client->QueueRequests(std::move(requests)).is_ok());

  event_handler.ExpectOnCompletion([](fidl::Event<fendpoint::Endpoint::OnCompletion>& event) {
    ASSERT_EQ(event.completion().size(), 1UL);
    EXPECT_EQ(event.completion()[0].status(), ZX_ERR_INVALID_ARGS);
  });
  ASSERT_TRUE(ep_client.HandleOneEvent(event_handler).ok());
}

TEST_F(UsbVirtualBusTest, FidlControlNonZeroOffsetTest) {
  EnableAndConnect();

  fidl::SyncClient<fendpoint::Endpoint> ep_client(
      ConnectToEndpoint<fhci::UsbHciService>(static_cast<uint8_t>(0)));
  EndpointHandler event_handler;

  constexpr size_t kVmoSize = 64;
  constexpr size_t kOffset = 16;
  auto data_ptr = RegisterVmo(ep_client, kVmoSize);
  ASSERT_TRUE(data_ptr.is_ok());
  memset(*data_ptr, 0, kVmoSize);

  std::vector<frequest::BufferRegion> buffer;
  buffer.emplace_back().vmo_id(1).offset(kOffset).size(sizeof(usb_device_descriptor_t));
  std::vector<frequest::Request> requests;
  requests.emplace_back(std::move(
      frequest::Request()
          .information(frequest::RequestInfo::WithControl(frequest::ControlRequestInfo().setup(
              fdescriptor::UsbSetup()
                  .bm_request_type(kStandardDeviceIn)
                  .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor))
                  .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
                  .w_index(0)
                  .w_length(sizeof(usb_device_descriptor_t)))))
          .data(std::move(buffer))));

  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) { env.dci_.ExpectControl(); });
  ASSERT_TRUE(ep_client->QueueRequests(std::move(requests)).is_ok());

  event_handler.ExpectOnCompletion(
      [ptr = *data_ptr](fidl::Event<fendpoint::Endpoint::OnCompletion>& event) {
        ASSERT_EQ(event.completion().size(), 1UL);
        ASSERT_EQ(event.completion()[0].status(), ZX_OK);
        ASSERT_EQ(event.completion()[0].transfer_size(), sizeof(usb_device_descriptor_t));
        for (size_t i = 0; i < kOffset; ++i) {
          EXPECT_EQ(ptr[i], 0u);
        }
        for (size_t i = 0; i < sizeof(usb_device_descriptor_t); ++i) {
          EXPECT_EQ(ptr[kOffset + i], static_cast<uint8_t>(i));
        }
      });
  ASSERT_TRUE(ep_client.HandleOneEvent(event_handler).ok());
}

TEST_F(UsbVirtualBusTest, FidlControlOutNonZeroOffsetTest) {
  EnableAndConnect();

  fidl::SyncClient<fendpoint::Endpoint> ep_client(
      ConnectToEndpoint<fhci::UsbHciService>(static_cast<uint8_t>(0)));
  EndpointHandler event_handler;

  constexpr size_t kVmoSize = 64;
  constexpr size_t kOffset = 20;
  constexpr uint16_t kPayloadSize = 12;
  auto data_ptr = RegisterVmo(ep_client, kVmoSize);
  ASSERT_TRUE(data_ptr.is_ok());
  memset(*data_ptr, 0, kVmoSize);
  for (size_t i = 0; i < kPayloadSize; ++i) {
    (*data_ptr)[kOffset + i] = static_cast<uint8_t>(0xA0 + i);
  }

  std::vector<frequest::BufferRegion> buffer;
  buffer.emplace_back().vmo_id(1).offset(kOffset).size(kPayloadSize);
  std::vector<frequest::Request> requests;
  requests.emplace_back(std::move(
      frequest::Request()
          .information(frequest::RequestInfo::WithControl(frequest::ControlRequestInfo().setup(
              fdescriptor::UsbSetup()
                  .bm_request_type(kStandardDeviceOut)
                  .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kSetDescriptor))
                  .w_value(0)
                  .w_index(0)
                  .w_length(kPayloadSize))))
          .data(std::move(buffer))));

  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) { env.dci_.ExpectControl(); });
  ASSERT_TRUE(ep_client->QueueRequests(std::move(requests)).is_ok());

  event_handler.ExpectOnCompletion([](fidl::Event<fendpoint::Endpoint::OnCompletion>& event) {
    ASSERT_EQ(event.completion().size(), 1UL);
    EXPECT_EQ(event.completion()[0].status(), ZX_OK);
    EXPECT_EQ(event.completion()[0].transfer_size(), 0u);
  });
  ASSERT_TRUE(ep_client.HandleOneEvent(event_handler).ok());

  auto write = driver_test().RunInEnvironmentTypeContext<std::vector<uint8_t>>(
      [](TestEnvironment& env) { return env.dci_.last_control_write(); });
  ASSERT_EQ(write.size(), kPayloadSize);
  for (size_t i = 0; i < kPayloadSize; ++i) {
    EXPECT_EQ(write[i], static_cast<uint8_t>(0xA0 + i));
  }
}

TEST_F(UsbVirtualBusTest, FidlControlValidationErrorsTest) {
  EnableAndConnect();

  fidl::SyncClient<fendpoint::Endpoint> ep_client(
      ConnectToEndpoint<fhci::UsbHciService>(static_cast<uint8_t>(0)));
  EndpointHandler event_handler;

  constexpr size_t kVmoSize = 32;
  ASSERT_TRUE(RegisterVmo(ep_client, kVmoSize, 1).is_ok());
  ASSERT_TRUE(RegisterVmo(ep_client, kVmoSize, 2).is_ok());

  constexpr uint8_t kVendorDeviceOut = 0x40;
  auto submit_control = [&](uint8_t bm_request_type, uint16_t w_length,
                            std::optional<std::vector<frequest::BufferRegion>> data,
                            bool expect_dci_control, zx_status_t expected_status,
                            size_t expected_transfer_size = 0) {
    frequest::Request req;
    req.information(frequest::RequestInfo::WithControl(
        frequest::ControlRequestInfo().setup(fdescriptor::UsbSetup()
                                                 .bm_request_type(bm_request_type)
                                                 .b_request(0)
                                                 .w_value(0)
                                                 .w_index(0)
                                                 .w_length(w_length))));
    if (data.has_value()) {
      req.data(std::move(*data));
    }
    if (expect_dci_control) {
      driver_test().RunInEnvironmentTypeContext(
          [](TestEnvironment& env) { env.dci_.ExpectControl(); });
    }
    std::vector<frequest::Request> requests;
    requests.push_back(std::move(req));
    ASSERT_TRUE(ep_client->QueueRequests(std::move(requests)).is_ok());

    event_handler.ExpectOnCompletion([expected_status, expected_transfer_size](
                                         fidl::Event<fendpoint::Endpoint::OnCompletion>& event) {
      ASSERT_EQ(event.completion().size(), 1UL);
      EXPECT_EQ(event.completion()[0].status(), expected_status);
      EXPECT_EQ(event.completion()[0].transfer_size(), expected_transfer_size);
    });
    ASSERT_TRUE(ep_client.HandleOneEvent(event_handler).ok());
  };

  // OUT control with w_length > 0 rejects missing/invalid/multi-region/OOB/undersized buffers.
  submit_control(kVendorDeviceOut, 8, std::nullopt, false, ZX_ERR_INVALID_ARGS);
  {
    std::vector<frequest::BufferRegion> missing_vmo(1);
    missing_vmo[0].offset(0).size(8);
    submit_control(kVendorDeviceOut, 8, std::move(missing_vmo), false, ZX_ERR_INVALID_ARGS);
  }
  {
    std::vector<frequest::BufferRegion> multi(2);
    multi[0].vmo_id(1).offset(0).size(4);
    multi[1].vmo_id(2).offset(0).size(4);
    submit_control(kVendorDeviceOut, 8, std::move(multi), false, ZX_ERR_NOT_SUPPORTED);
  }
  {
    std::vector<frequest::BufferRegion> oob_offset(1);
    oob_offset[0].vmo_id(1).offset(kVmoSize).size(0);
    submit_control(kVendorDeviceOut, 8, std::move(oob_offset), false, ZX_ERR_OUT_OF_RANGE);
  }
  {
    std::vector<frequest::BufferRegion> overflow(1);
    overflow[0].vmo_id(1).offset(28).size(8);
    submit_control(kVendorDeviceOut, 8, std::move(overflow), false, ZX_ERR_OUT_OF_RANGE);
  }
  {
    std::vector<frequest::BufferRegion> undersized(1);
    undersized[0].vmo_id(1).offset(0).size(4);
    submit_control(kVendorDeviceOut, 8, std::move(undersized), false, ZX_ERR_BUFFER_TOO_SMALL);
  }

  // IN control with w_length > 0 rejects missing or undersized buffers, while w_length == 0
  // succeeds without a buffer.
  submit_control(kStandardDeviceIn, 8, std::nullopt, true, ZX_ERR_INVALID_ARGS);
  {
    std::vector<frequest::BufferRegion> undersized(1);
    undersized[0].vmo_id(1).offset(0).size(4);
    submit_control(kStandardDeviceIn, 8, std::move(undersized), true, ZX_ERR_BUFFER_TOO_SMALL);
  }
  submit_control(kStandardDeviceIn, 0, std::nullopt, true, ZX_OK, 0);
}

TEST_F(UsbVirtualBusTest, BanjoBufferValidationTest) {
  EnableAndConnect();

  const size_t parent_req_size = driver_test().RunInDriverContext<size_t>(
      [](UsbVirtualBus& driver) { return driver.host()->UsbHciGetRequestSize(); });

  struct CallbackCtx {
    zx_status_t status = ZX_OK;
    zx_off_t actual = 0;
    libsync::Completion done;
    size_t parent_req_size = 0;
    zx_vaddr_t orig_virt = 0;
    uint64_t orig_size = 0;
    uint64_t orig_offset = 0;
  };

  auto submit_banjo = [&](uint8_t ep_addr, uint64_t alloc_size,
                          fit::function<void(usb_request_t*)> configure,
                          zx_status_t expected_status) {
    std::optional<usb::Request<void>> req;
    ASSERT_EQ(usb::Request<void>::Alloc(&req, alloc_size, ep_addr, parent_req_size), ZX_OK);
    usb_request_t* raw = req->request();

    CallbackCtx ctx{
        .parent_req_size = parent_req_size,
        .orig_virt = raw->virt,
        .orig_size = raw->size,
        .orig_offset = raw->offset,
    };
    configure(raw);

    usb_request_complete_callback_t cb = {
        .callback = [](void* ctx_ptr, usb_request_t* req_ptr) {
          auto* c = static_cast<CallbackCtx*>(ctx_ptr);
          c->status = req_ptr->response.status;
          c->actual = req_ptr->response.actual;
          req_ptr->virt = c->orig_virt;
          req_ptr->size = c->orig_size;
          req_ptr->offset = c->orig_offset;
          usb::Request<void> owned(req_ptr, c->parent_req_size);
          c->done.Signal();
        },
        .ctx = &ctx,
    };

    usb_request_t* taken = req->take();
    driver_test().RunInDriverContext(
        [&](UsbVirtualBus& driver) { driver.host()->UsbHciRequestQueue(taken, &cb); });
    ctx.done.Wait();
    EXPECT_EQ(ctx.status, expected_status);
    EXPECT_EQ(ctx.actual, 0u);
  };

  // Control OUT bounds checks against setup.w_length.
  auto set_control_out = [](usb_request_t* raw, uint16_t w_length) {
    raw->setup.bm_request_type = kStandardDeviceOut;
    raw->setup.b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kSetDescriptor);
    raw->setup.w_length = w_length;
  };
  submit_banjo(
      0, 16,
      [&](usb_request_t* raw) {
        set_control_out(raw, 16);
        raw->header.length = 8;
      },
      ZX_ERR_BUFFER_TOO_SMALL);
  submit_banjo(
      0, 16,
      [&](usb_request_t* raw) {
        set_control_out(raw, 8);
        raw->size = 4;
        raw->offset = 8;
      },
      ZX_ERR_BUFFER_TOO_SMALL);
  submit_banjo(
      0, 16,
      [&](usb_request_t* raw) {
        set_control_out(raw, 8);
        raw->offset = 12;
      },
      ZX_ERR_BUFFER_TOO_SMALL);
  submit_banjo(
      0, 0,
      [&](usb_request_t* raw) {
        set_control_out(raw, 8);
        raw->header.length = 8;
        raw->size = 16;
        raw->offset = 4;
      },
      ZX_ERR_BUFFER_TOO_SMALL);

  // Bulk OUT bounds and null-virt checks in ProcessRequests() (min_size == 0).
  const uint8_t kOutEp = 1 | fidl::ToUnderlying(fdescriptor::EndpointDirection::kOut);
  submit_banjo(
      kOutEp, 16, [&](usb_request_t* raw) { raw->header.length = 24; }, ZX_ERR_BUFFER_TOO_SMALL);
  submit_banjo(
      kOutEp, 0,
      [&](usb_request_t* raw) {
        raw->header.length = 8;
        raw->size = 16;
        raw->offset = 4;
      },
      ZX_ERR_BUFFER_TOO_SMALL);
}

TEST_F(UsbVirtualBusTest, RegisterClientProvidedVmoValidationTest) {
  EnableAndConnect();

  const uint8_t kOutEp = 1u | fidl::ToUnderlying(fdescriptor::EndpointDirection::kOut);
  fidl::SyncClient<fendpoint::Endpoint> device_ep(ConnectToEndpoint<fdci::UsbDciService>(kOutEp));

  const size_t page_size = zx_system_get_page_size();
  zx::vmo shared_vmo;
  ASSERT_EQ(zx::vmo::create(page_size, 0, &shared_vmo), ZX_OK);

  zx_info_handle_basic_t orig_info{};
  ASSERT_EQ(
      shared_vmo.get_info(ZX_INFO_HANDLE_BASIC, &orig_info, sizeof(orig_info), nullptr, nullptr),
      ZX_OK);

  zx::vmo dup_for_ep;
  ASSERT_EQ(shared_vmo.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup_for_ep), ZX_OK);
  zx::vmo dup_duplicate_id;
  ASSERT_EQ(shared_vmo.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup_duplicate_id), ZX_OK);
  zx::vmo dup_invalid_both;
  ASSERT_EQ(shared_vmo.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup_invalid_both), ZX_OK);
  zx::vmo resizable_vmo;
  ASSERT_EQ(zx::vmo::create(page_size, ZX_VMO_RESIZABLE, &resizable_vmo), ZX_OK);
  zx::pager pager;
  ASSERT_EQ(zx::pager::create(0, &pager), ZX_OK);
  zx::port pager_port;
  ASSERT_EQ(zx::port::create(0, &pager_port), ZX_OK);
  zx::vmo pager_vmo;
  ASSERT_EQ(pager.create_vmo(0, pager_port, 0, page_size, &pager_vmo), ZX_OK);
  zx::vmo no_dup_vmo;
  ASSERT_EQ(shared_vmo.duplicate(orig_info.rights & ~ZX_RIGHT_DUPLICATE, &no_dup_vmo), ZX_OK);
  zx::vmo no_map_vmo;
  ASSERT_EQ(shared_vmo.duplicate(orig_info.rights & ~ZX_RIGHT_MAP, &no_map_vmo), ZX_OK);
  zx::vmo no_read_vmo;
  ASSERT_EQ(shared_vmo.duplicate(orig_info.rights & ~ZX_RIGHT_READ, &no_read_vmo), ZX_OK);
  zx::vmo no_write_vmo;
  ASSERT_EQ(shared_vmo.duplicate(orig_info.rights & ~ZX_RIGHT_WRITE, &no_write_vmo), ZX_OK);
  zx::vmo zero_vmo;
  ASSERT_EQ(zx::vmo::create(0, 0, &zero_vmo), ZX_OK);
  zx::vmo discardable_vmo;
  ASSERT_EQ(zx::vmo::create(page_size, ZX_VMO_DISCARDABLE, &discardable_vmo), ZX_OK);
  zx::vmo uncached_vmo;
  ASSERT_EQ(zx::vmo::create(page_size, 0, &uncached_vmo), ZX_OK);
  ASSERT_EQ(uncached_vmo.set_cache_policy(ZX_CACHE_POLICY_UNCACHED), ZX_OK);
  zx::vmo unbounded_vmo;
  ASSERT_EQ(zx::vmo::create(0, ZX_VMO_UNBOUNDED, &unbounded_vmo), ZX_OK);
  constexpr uint64_t kMaxVmoSize = 4ULL * 1024 * 1024;
  zx::vmo exact_max_vmo;
  ASSERT_EQ(zx::vmo::create(kMaxVmoSize, 0, &exact_max_vmo), ZX_OK);
  zx_info_handle_basic_t exact_max_info{};
  ASSERT_EQ(exact_max_vmo.get_info(ZX_INFO_HANDLE_BASIC, &exact_max_info, sizeof(exact_max_info),
                                   nullptr, nullptr),
            ZX_OK);
  zx::vmo over_max_vmo;
  ASSERT_EQ(zx::vmo::create(kMaxVmoSize + page_size, 0, &over_max_vmo), ZX_OK);

  std::vector<fendpoint::VmoInfo> vmo_infos;
  // Valid client-supplied VMO (`size` omitted).
  vmo_infos.emplace_back(std::move(fendpoint::VmoInfo().id(42).vmo(std::move(dup_for_ep))));
  // Invalid: missing `id`.
  vmo_infos.emplace_back(std::move(fendpoint::VmoInfo().size(page_size)));
  // Invalid: duplicate `id`.
  vmo_infos.emplace_back(std::move(fendpoint::VmoInfo().id(42).vmo(std::move(dup_duplicate_id))));
  // Invalid: `size == 0`.
  vmo_infos.emplace_back(std::move(fendpoint::VmoInfo().id(43).size(0)));
  // Invalid: both `size` and `vmo` provided.
  vmo_infos.emplace_back(
      std::move(fendpoint::VmoInfo().id(44).size(page_size).vmo(std::move(dup_invalid_both))));
  // Invalid: neither `size` nor `vmo` provided.
  vmo_infos.emplace_back(std::move(fendpoint::VmoInfo().id(45)));
  // Invalid: resizable VMO.
  vmo_infos.emplace_back(std::move(fendpoint::VmoInfo().id(46).vmo(std::move(resizable_vmo))));
  // Invalid: pager-backed VMO.
  vmo_infos.emplace_back(std::move(fendpoint::VmoInfo().id(47).vmo(std::move(pager_vmo))));
  // Invalid: missing required rights.
  vmo_infos.emplace_back(std::move(fendpoint::VmoInfo().id(48).vmo(std::move(no_dup_vmo))));
  vmo_infos.emplace_back(std::move(fendpoint::VmoInfo().id(49).vmo(std::move(no_map_vmo))));
  vmo_infos.emplace_back(std::move(fendpoint::VmoInfo().id(50).vmo(std::move(no_read_vmo))));
  vmo_infos.emplace_back(std::move(fendpoint::VmoInfo().id(51).vmo(std::move(no_write_vmo))));
  // Invalid: 0-byte client VMO.
  vmo_infos.emplace_back(std::move(fendpoint::VmoInfo().id(52).vmo(std::move(zero_vmo))));
  // Invalid: discardable VMO.
  vmo_infos.emplace_back(std::move(fendpoint::VmoInfo().id(53).vmo(std::move(discardable_vmo))));
  // Invalid: non-cached VMO.
  vmo_infos.emplace_back(std::move(fendpoint::VmoInfo().id(54).vmo(std::move(uncached_vmo))));
  // Invalid: oversized `ZX_VMO_UNBOUNDED` VMO and oversized `size`.
  vmo_infos.emplace_back(std::move(fendpoint::VmoInfo().id(55).vmo(std::move(unbounded_vmo))));
  vmo_infos.emplace_back(
      std::move(fendpoint::VmoInfo().id(56).size(std::numeric_limits<uint64_t>::max())));
  // Valid boundary: exact 4 MiB client VMO and server-allocated `size`.
  vmo_infos.emplace_back(std::move(fendpoint::VmoInfo().id(57).vmo(std::move(exact_max_vmo))));
  vmo_infos.emplace_back(std::move(fendpoint::VmoInfo().id(58).size(kMaxVmoSize)));
  // Invalid boundary: 4 MiB + page_size client VMO and 4 MiB + 1 `size`.
  vmo_infos.emplace_back(std::move(fendpoint::VmoInfo().id(59).vmo(std::move(over_max_vmo))));
  vmo_infos.emplace_back(std::move(fendpoint::VmoInfo().id(60).size(kMaxVmoSize + 1)));

  auto res = device_ep->RegisterVmos({std::move(vmo_infos)});
  ASSERT_TRUE(res.is_ok()) << res.error_value().FormatDescription();
  ASSERT_EQ(res->vmos().size(), 3u);

  EXPECT_EQ(res->vmos().at(0).id(), 42u);
  const auto& opt_vmo = res->vmos().at(0).vmo();
  ASSERT_TRUE(opt_vmo.has_value());
  zx_info_handle_basic_t ret_info{};
  ASSERT_EQ(opt_vmo->get_info(ZX_INFO_HANDLE_BASIC, &ret_info, sizeof(ret_info), nullptr, nullptr),
            ZX_OK);
  EXPECT_EQ(ret_info.koid, orig_info.koid);

  EXPECT_EQ(res->vmos().at(1).id(), 57u);
  const auto& opt_max_vmo = res->vmos().at(1).vmo();
  ASSERT_TRUE(opt_max_vmo.has_value());
  zx_info_handle_basic_t ret_max_info{};
  ASSERT_EQ(opt_max_vmo->get_info(ZX_INFO_HANDLE_BASIC, &ret_max_info, sizeof(ret_max_info),
                                  nullptr, nullptr),
            ZX_OK);
  EXPECT_EQ(ret_max_info.koid, exact_max_info.koid);

  EXPECT_EQ(res->vmos().at(2).id(), 58u);
  const auto& opt_alloc_max_vmo = res->vmos().at(2).vmo();
  ASSERT_TRUE(opt_alloc_max_vmo.has_value());
  uint64_t alloc_max_size = 0;
  ASSERT_EQ(opt_alloc_max_vmo->get_size(&alloc_max_size), ZX_OK);
  EXPECT_EQ(alloc_max_size, kMaxVmoSize);

  auto unreg = device_ep->UnregisterVmos({{42, 57, 58}});
  ASSERT_TRUE(unreg.is_ok()) << unreg.error_value().FormatDescription();
  EXPECT_TRUE(unreg->failed_vmo_ids().empty());
  EXPECT_TRUE(unreg->errors().empty());
}

TEST_F(UsbVirtualBusTest, RegisterClientProvidedVmoSharedLoopbackTest) {
  EnableAndConnect();

  const uint8_t kOutEp = 1u | fidl::ToUnderlying(fdescriptor::EndpointDirection::kOut);
  const uint8_t kInEp = 2u | fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn);
  fidl::SyncClient<fendpoint::Endpoint> host_out(ConnectToEndpoint<fhci::UsbHciService>(kOutEp));
  fidl::SyncClient<fendpoint::Endpoint> device_out(ConnectToEndpoint<fdci::UsbDciService>(kOutEp));
  fidl::SyncClient<fendpoint::Endpoint> host_in(ConnectToEndpoint<fhci::UsbHciService>(kInEp));
  fidl::SyncClient<fendpoint::Endpoint> device_in(ConnectToEndpoint<fdci::UsbDciService>(kInEp));

  const size_t page_size = zx_system_get_page_size();
  zx::vmo shared_vmo;
  ASSERT_EQ(zx::vmo::create(page_size, 0, &shared_vmo), ZX_OK);

  auto register_shared = [&](fidl::SyncClient<fendpoint::Endpoint>& ep) {
    zx::vmo dup;
    ASSERT_EQ(shared_vmo.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup), ZX_OK);
    std::vector<fendpoint::VmoInfo> vmo_infos;
    vmo_infos.emplace_back(std::move(fendpoint::VmoInfo().id(42).vmo(std::move(dup))));
    auto res = ep->RegisterVmos({std::move(vmo_infos)});
    ASSERT_TRUE(res.is_ok()) << res.error_value().FormatDescription();
    ASSERT_EQ(res->vmos().size(), 1u);
    EXPECT_EQ(res->vmos().at(0).id(), 42u);
  };

  // Register the same shared VMO under VmoId 42 on both device OUT and device IN endpoints.
  ASSERT_NO_FATAL_FAILURE(register_shared(device_out));
  ASSERT_NO_FATAL_FAILURE(register_shared(device_in));

  static constexpr size_t kDataSize = 14;
  auto host_out_data = RegisterVmo(host_out, kDataSize);
  ASSERT_TRUE(host_out_data.is_ok());
  auto host_in_data = RegisterVmo(host_in, kDataSize);
  ASSERT_TRUE(host_in_data.is_ok());
  for (size_t i = 0; i < kDataSize; i++) {
    (*host_out_data)[i] = static_cast<uint8_t>(i);
  }

  auto queue_vmo_req = [](fidl::SyncClient<fendpoint::Endpoint>& ep, uint64_t vmo_id, size_t size) {
    std::vector<frequest::Request> requests;
    std::vector<frequest::BufferRegion> buffer;
    buffer.emplace_back().vmo_id(vmo_id).offset(0).size(size);
    requests.emplace_back(
        std::move(frequest::Request()
                      .information(frequest::RequestInfo::WithBulk(frequest::BulkRequestInfo()))
                      .data(std::move(buffer))));
    ASSERT_TRUE(ep->QueueRequests(std::move(requests)).is_ok());
  };

  // Host OUT -> device_out writes into shared_vmo (VmoId 42).
  ASSERT_NO_FATAL_FAILURE(queue_vmo_req(device_out, 42, kDataSize));
  ASSERT_NO_FATAL_FAILURE(queue_vmo_req(host_out, 1, kDataSize));
  EndpointHandler host_out_handler;
  host_out_handler.ExpectOnCompletion(EndpointHandler::ExpectOnCompletionVmo(kDataSize));
  ASSERT_TRUE(host_out.HandleOneEvent(host_out_handler).ok());
  EndpointHandler device_out_handler;
  device_out_handler.ExpectOnCompletion(EndpointHandler::ExpectOnCompletionVmo(kDataSize));
  ASSERT_TRUE(device_out.HandleOneEvent(device_out_handler).ok());

  // Device IN loops back directly from shared_vmo (VmoId 42) without copying -> host_in.
  ASSERT_NO_FATAL_FAILURE(queue_vmo_req(host_in, 1, kDataSize));
  ASSERT_NO_FATAL_FAILURE(queue_vmo_req(device_in, 42, kDataSize));
  EndpointHandler device_in_handler;
  device_in_handler.ExpectOnCompletion(EndpointHandler::ExpectOnCompletionVmo(kDataSize));
  ASSERT_TRUE(device_in.HandleOneEvent(device_in_handler).ok());
  EndpointHandler host_in_handler;
  host_in_handler.ExpectOnCompletion(
      EndpointHandler::ExpectOnCompletionVmo(kDataSize, *host_in_data));
  ASSERT_TRUE(host_in.HandleOneEvent(host_in_handler).ok());

  // Unregistering VmoId 42 on device_out must leave device_in's mapping intact.
  auto unreg_out = device_out->UnregisterVmos({{42}});
  ASSERT_TRUE(unreg_out.is_ok()) << unreg_out.error_value().FormatDescription();
  EXPECT_TRUE(unreg_out->failed_vmo_ids().empty());

  const uint8_t updated[kDataSize] = {
      0xAA, 0xBB, 0xCC, 0xDD, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0x00,
  };
  ASSERT_EQ(shared_vmo.write(updated, 0, sizeof(updated)), ZX_OK);
  ASSERT_NO_FATAL_FAILURE(queue_vmo_req(host_in, 1, kDataSize));
  ASSERT_NO_FATAL_FAILURE(queue_vmo_req(device_in, 42, kDataSize));
  device_in_handler.ExpectOnCompletion(EndpointHandler::ExpectOnCompletionVmo(kDataSize));
  ASSERT_TRUE(device_in.HandleOneEvent(device_in_handler).ok());
  host_in_handler.ExpectOnCompletion(EndpointHandler::ExpectOnCompletionVmo(kDataSize));
  ASSERT_TRUE(host_in.HandleOneEvent(host_in_handler).ok());
  EXPECT_EQ(memcmp(*host_in_data, updated, sizeof(updated)), 0);

  auto unreg_in = device_in->UnregisterVmos({{42}});
  ASSERT_TRUE(unreg_in.is_ok()) << unreg_in.error_value().FormatDescription();
  EXPECT_TRUE(unreg_in->failed_vmo_ids().empty());
}

TEST_F(UsbVirtualBusTest, DisconnectEndpointAndRebindTest) {
  EnableAndConnect();

  auto dci_client = driver_test().Connect<fdci::UsbDciService::Device>();
  ASSERT_TRUE(dci_client.is_ok());
  fidl::SyncClient dci(std::move(*dci_client));

  // Invalid endpoint addresses (EP0 and reserved bits) fail with ZX_ERR_INVALID_ARGS.
  for (uint8_t bad_addr : {uint8_t{0x00}, uint8_t{0x80}, uint8_t{0x11}, uint8_t{0x7F}}) {
    auto res = dci->DisconnectEndpoint({bad_addr});
    ASSERT_TRUE(res.is_error());
    ASSERT_TRUE(res.error_value().is_domain_error());
    EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_INVALID_ARGS);
  }

  const uint8_t kOutEp = 1u | fidl::ToUnderlying(fdescriptor::EndpointDirection::kOut);
  fidl::SyncClient<fendpoint::Endpoint> host_ep(ConnectToEndpoint<fhci::UsbHciService>(kOutEp));
  fidl::SyncClient<fendpoint::Endpoint> dev_ep1(ConnectToEndpoint<fdci::UsbDciService>(kOutEp));
  EndpointHandler host_handler;
  EndpointHandler dev_handler;

  // Connecting a second channel while bound returns ZX_ERR_ALREADY_BOUND without disturbing
  // the existing connection.
  {
    auto [dup_client, dup_server] = fidl::Endpoints<fendpoint::Endpoint>::Create();
    auto dup_res = dci->ConnectToEndpoint({kOutEp, std::move(dup_server)});
    ASSERT_TRUE(dup_res.is_error());
    ASSERT_TRUE(dup_res.error_value().is_domain_error());
    EXPECT_EQ(dup_res.error_value().domain_error(), ZX_ERR_ALREADY_BOUND);
  }

  // Queue a pending bulk request on dev_ep1 and fence before disconnecting.
  constexpr size_t kDataSize = 16;
  {
    auto dev_ptr1 = RegisterVmo(dev_ep1, kDataSize, 1);
    ASSERT_TRUE(dev_ptr1.is_ok());
    ASSERT_NO_FATAL_FAILURE(QueueBulkVmoRequest(dev_ep1, 1, kDataSize));
  }

  // Verify dev_ep1 is still alive and serving requests, which also fences the queued request above.
  ASSERT_NO_FATAL_FAILURE(FenceEndpoint(dev_ep1));

  // Disconnect the active endpoint and confirm the previous channel closes with ZX_ERR_CANCELED
  // without sending final OnCompletion events.
  {
    auto disconnect_res = dci->DisconnectEndpoint({kOutEp});
    ASSERT_TRUE(disconnect_res.is_ok()) << disconnect_res.error_value().FormatDescription();
  }
  {
    fidl::Status event_status = dev_ep1.HandleOneEvent(dev_handler);
    ASSERT_FALSE(event_status.ok());
    EXPECT_EQ(event_status.status(), ZX_ERR_CANCELED);
  }

  // Calling DisconnectEndpoint when already unbound is idempotent.
  {
    auto disconnect_res = dci->DisconnectEndpoint({kOutEp});
    ASSERT_TRUE(disconnect_res.is_ok()) << disconnect_res.error_value().FormatDescription();
  }

  // Rebind via ConnectToEndpoint and verify bulk transfers succeed on the new channel.
  auto [dev_ep2_client, dev_ep2_server] = fidl::Endpoints<fendpoint::Endpoint>::Create();
  {
    auto rebind_res = dci->ConnectToEndpoint({kOutEp, std::move(dev_ep2_server)});
    ASSERT_TRUE(rebind_res.is_ok()) << rebind_res.error_value().FormatDescription();
  }
  fidl::SyncClient<fendpoint::Endpoint> dev_ep2(std::move(dev_ep2_client));

  auto host_ptr = RegisterVmo(host_ep, kDataSize);
  ASSERT_TRUE(host_ptr.is_ok());
  auto dev_ptr = RegisterVmo(dev_ep2, kDataSize);
  ASSERT_TRUE(dev_ptr.is_ok());
  for (size_t i = 0; i < kDataSize; ++i) {
    (*host_ptr)[i] = static_cast<uint8_t>(i);
    (*dev_ptr)[i] = 0;
  }
  ASSERT_NO_FATAL_FAILURE(QueueBulkVmoRequest(dev_ep2, 1, kDataSize));
  ASSERT_NO_FATAL_FAILURE(QueueBulkVmoRequest(host_ep, 1, kDataSize));

  host_handler.ExpectOnCompletion(EndpointHandler::ExpectOnCompletionVmo(kDataSize));
  dev_handler.ExpectOnCompletion(EndpointHandler::ExpectOnCompletionVmo(kDataSize, *dev_ptr));
  ASSERT_TRUE(host_ep.HandleOneEvent(host_handler).ok());
  ASSERT_TRUE(dev_ep2.HandleOneEvent(dev_handler).ok());
}

TEST_F(UsbVirtualBusTest, PeerCloseDrainsPendingRequestsBeforeRebindTest) {
  EnableAndConnect();

  auto dci_client = driver_test().Connect<fdci::UsbDciService::Device>();
  ASSERT_TRUE(dci_client.is_ok());
  fidl::SyncClient dci(std::move(*dci_client));

  const uint8_t kOutEp = 1u | fidl::ToUnderlying(fdescriptor::EndpointDirection::kOut);
  fidl::SyncClient<fendpoint::Endpoint> host_ep(ConnectToEndpoint<fhci::UsbHciService>(kOutEp));
  fidl::SyncClient<fendpoint::Endpoint> dev_ep1(ConnectToEndpoint<fdci::UsbDciService>(kOutEp));
  EndpointHandler host_handler;
  EndpointHandler dev_handler;

  constexpr size_t kDataSize = 16;
  auto dev_ptr1 = RegisterVmo(dev_ep1, kDataSize, 1);
  ASSERT_TRUE(dev_ptr1.is_ok());
  ASSERT_NO_FATAL_FAILURE(QueueBulkVmoRequest(dev_ep1, 1, kDataSize));
  // Fence QueueRequests before closing the channel.
  ASSERT_NO_FATAL_FAILURE(FenceEndpoint(dev_ep1));

  // Close dev_ep1 without calling DisconnectEndpoint and wait until dev_ep2 can bind.
  dev_ep1 = {};
  fidl::SyncClient<fendpoint::Endpoint> dev_ep2;
  driver_test().runtime().RunUntil([&] {
    auto [client_end, server_end] = fidl::Endpoints<fendpoint::Endpoint>::Create();
    auto res = dci->ConnectToEndpoint({kOutEp, std::move(server_end)});
    if (res.is_ok()) {
      dev_ep2.Bind(std::move(client_end));
      return true;
    }
    return false;
  });

  // Register VMO ID 1 on dev_ep2 with a sentinel pattern without queueing any request yet.
  auto dev_ptr2 = RegisterVmo(dev_ep2, kDataSize, 1);
  ASSERT_TRUE(dev_ptr2.is_ok());
  memset(*dev_ptr2, 0xCC, kDataSize);

  // Queue host OUT data. Because dev_ep1's pending request was drained on unbind, host data must
  // not be consumed into dev_ep2's VMO ID 1 or produce a completion on dev_ep2.
  auto host_ptr = RegisterVmo(host_ep, kDataSize, 1);
  ASSERT_TRUE(host_ptr.is_ok());
  for (size_t i = 0; i < kDataSize; ++i) {
    (*host_ptr)[i] = static_cast<uint8_t>(i);
  }
  ASSERT_NO_FATAL_FAILURE(QueueBulkVmoRequest(host_ep, 1, kDataSize));
  // Fence both channels so ProcessRequests runs on the bus dispatcher.
  ASSERT_NO_FATAL_FAILURE(FenceEndpoint(host_ep));
  ASSERT_NO_FATAL_FAILURE(FenceEndpoint(dev_ep2));

  for (size_t i = 0; i < kDataSize; ++i) {
    EXPECT_EQ((*dev_ptr2)[i], 0xCC);
  }
  zx_signals_t observed = 0;
  EXPECT_EQ(dev_ep2.client_end().channel().wait_one(ZX_CHANNEL_READABLE, zx::time::infinite_past(),
                                                    &observed),
            ZX_ERR_TIMED_OUT);

  // Now queue dev_ep2's own bulk request and verify the host transfer completes into dev_ep2.
  ASSERT_NO_FATAL_FAILURE(QueueBulkVmoRequest(dev_ep2, 1, kDataSize));

  host_handler.ExpectOnCompletion(EndpointHandler::ExpectOnCompletionVmo(kDataSize));
  dev_handler.ExpectOnCompletion(EndpointHandler::ExpectOnCompletionVmo(kDataSize, *dev_ptr2));
  ASSERT_TRUE(host_ep.HandleOneEvent(host_handler).ok());
  ASSERT_TRUE(dev_ep2.HandleOneEvent(dev_handler).ok());
}

TEST_F(UsbVirtualBusTest, StaleEp0ControlCompletionDoesNotAffectReboundClientTest) {
  EnableAndConnect();

  fidl::SyncClient<fendpoint::Endpoint> ep0_1(
      ConnectToEndpoint<fhci::UsbHciService>(static_cast<uint8_t>(0)));
  constexpr size_t kDataSize = sizeof(usb_device_descriptor_t);
  auto ptr1 = RegisterVmo(ep0_1, kDataSize, 1);
  ASSERT_TRUE(ptr1.is_ok());

  {
    std::vector<frequest::BufferRegion> buffer;
    buffer.emplace_back().vmo_id(1).offset(0).size(kDataSize);
    std::vector<frequest::Request> requests;
    requests.emplace_back(std::move(
        frequest::Request()
            .information(frequest::RequestInfo::WithControl(frequest::ControlRequestInfo().setup(
                fdescriptor::UsbSetup()
                    .bm_request_type(kStandardDeviceIn)
                    .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor))
                    .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
                    .w_index(0)
                    .w_length(kDataSize))))
            .data(std::move(buffer))));
    ASSERT_TRUE(ep0_1->QueueRequests(std::move(requests)).is_ok());
  }

  // Wait for the control request to arrive at FakeDci and pause there.
  libsync::Completion* wait = nullptr;
  driver_test().RunInEnvironmentTypeContext(
      [&wait](TestEnvironment& env) { wait = &env.dci_.wait_for_control(); });
  wait->Wait();

  // Close the first EP0 client and wait until a new client can bind to EP0.
  ep0_1 = {};
  auto hci_client = driver_test().Connect<fhci::UsbHciService::Device>();
  ASSERT_TRUE(hci_client.is_ok());
  fidl::SyncClient<fendpoint::Endpoint> ep0_2;
  driver_test().runtime().RunUntil([&] {
    auto [client_end, server_end] = fidl::Endpoints<fendpoint::Endpoint>::Create();
    auto res = fidl::WireCall(*hci_client)->ConnectToEndpoint(0, 0, std::move(server_end));
    if (res.ok() && res->is_ok()) {
      ep0_2.Bind(std::move(client_end));
      return true;
    }
    return false;
  });

  // Register VMO ID 1 on the new client and initialize it with a sentinel pattern.
  auto ptr2 = RegisterVmo(ep0_2, kDataSize, 1);
  ASSERT_TRUE(ptr2.is_ok());
  memset(*ptr2, 0xCC, kDataSize);

  // Now complete the stale control transfer from ep0_1 with distinct bytes.
  driver_test().RunInEnvironmentTypeContext([&](TestEnvironment& env) {
    env.dci_.ReplyStoredControl(std::vector<uint8_t>(kDataSize, 0xAB));
  });

  // Fence ep0_2 with a two-way call to ensure the Control callback has run on the bus dispatcher.
  ASSERT_NO_FATAL_FAILURE(FenceEndpoint(ep0_2));

  // Neither the new client's VMO nor its event stream may be touched by the stale completion.
  for (size_t i = 0; i < kDataSize; ++i) {
    EXPECT_EQ((*ptr2)[i], 0xCC);
  }
  zx_signals_t observed = 0;
  EXPECT_EQ(ep0_2.client_end().channel().wait_one(ZX_CHANNEL_READABLE, zx::time::infinite_past(),
                                                  &observed),
            ZX_ERR_TIMED_OUT);
}

TEST_F(UsbVirtualBusTest, StallHoldsPreHaltParksNewAndAbortsOnClearStallTest) {
  EnableAndConnect();

  constexpr uint8_t kOutEp = 0x01;
  constexpr size_t kDataSize = 16;

  auto hci_client = driver_test().Connect<fhci::UsbHciService::Device>();
  ASSERT_TRUE(hci_client.is_ok());
  auto dci_client = driver_test().Connect<fdci::UsbDciService::Device>();
  ASSERT_TRUE(dci_client.is_ok());
  fidl::SyncClient<fdci::UsbDci> dci(std::move(*dci_client));

  auto [host_ep_client, host_ep_server] = fidl::Endpoints<fendpoint::Endpoint>::Create();
  {
    auto res = fidl::WireCall(*hci_client)->ConnectToEndpoint(0, kOutEp, std::move(host_ep_server));
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_ok());
  }
  fidl::SyncClient<fendpoint::Endpoint> host_ep(std::move(host_ep_client));

  auto [dev_ep_client, dev_ep_server] = fidl::Endpoints<fendpoint::Endpoint>::Create();
  {
    auto res = dci->ConnectToEndpoint({kOutEp, std::move(dev_ep_server)});
    ASSERT_TRUE(res.is_ok()) << res.error_value().FormatDescription();
  }
  fidl::SyncClient<fendpoint::Endpoint> dev_ep(std::move(dev_ep_client));

  auto host_ptr = RegisterVmo(host_ep, kDataSize, 1);
  ASSERT_TRUE(host_ptr.is_ok());
  auto dev_ptr1 = RegisterVmo(dev_ep, kDataSize, 1);
  ASSERT_TRUE(dev_ptr1.is_ok());
  auto dev_ptr2 = RegisterVmo(dev_ep, kDataSize, 2);
  ASSERT_TRUE(dev_ptr2.is_ok());
  for (size_t i = 0; i < kDataSize; ++i) {
    (*host_ptr)[i] = static_cast<uint8_t>(0x30 + i);
    (*dev_ptr1)[i] = 0;
    (*dev_ptr2)[i] = 0;
  }

  EndpointHandler host_handler;
  EndpointHandler dev_handler;

  // 1. Queue pre-halt device request 1; ClearStall while unstalled must be a no-op.
  ASSERT_NO_FATAL_FAILURE(QueueBulkVmoRequest(dev_ep, 1, kDataSize));
  ASSERT_NO_FATAL_FAILURE(FenceEndpoint(dev_ep));
  ASSERT_TRUE(dci->EndpointClearStall({kOutEp}).is_ok());
  ASSERT_NO_FATAL_FAILURE(FenceEndpoint(dev_ep));
  {
    zx_signals_t observed = 0;
    EXPECT_EQ(dev_ep.client_end().channel().wait_one(ZX_CHANNEL_READABLE, zx::time::infinite_past(),
                                                     &observed),
              ZX_ERR_TIMED_OUT);
  }

  // 2. EndpointSetStall holds pre-halt device request 1 (no device completion yet).
  ASSERT_TRUE(dci->EndpointSetStall({kOutEp}).is_ok());
  ASSERT_NO_FATAL_FAILURE(FenceEndpoint(dev_ep));
  {
    zx_signals_t observed = 0;
    EXPECT_EQ(dev_ep.client_end().channel().wait_one(ZX_CHANNEL_READABLE, zx::time::infinite_past(),
                                                     &observed),
              ZX_ERR_TIMED_OUT);
  }

  // 3. Host transfer while stalled immediately fails with ZX_ERR_IO_REFUSED.
  ASSERT_NO_FATAL_FAILURE(QueueBulkVmoRequest(host_ep, 1, kDataSize));
  host_handler.ExpectOnCompletion([](const fendpoint::EndpointOnCompletionRequest& event) {
    ASSERT_EQ(event.completion().size(), 1u);
    EXPECT_EQ(event.completion()[0].status(), ZX_ERR_IO_REFUSED);
    EXPECT_EQ(event.completion()[0].transfer_size(), 0u);
  });
  ASSERT_TRUE(host_ep.HandleOneEvent(host_handler).ok());

  // 4. Device request 2 queued while stalled is parked; duplicate SetStall does not complete it.
  ASSERT_NO_FATAL_FAILURE(QueueBulkVmoRequest(dev_ep, 2, kDataSize));
  ASSERT_NO_FATAL_FAILURE(FenceEndpoint(dev_ep));
  ASSERT_TRUE(dci->EndpointSetStall({kOutEp}).is_ok());
  ASSERT_NO_FATAL_FAILURE(FenceEndpoint(dev_ep));
  {
    zx_signals_t observed = 0;
    EXPECT_EQ(dev_ep.client_end().channel().wait_one(ZX_CHANNEL_READABLE, zx::time::infinite_past(),
                                                     &observed),
              ZX_ERR_TIMED_OUT);
  }

  // 5. EndpointClearStall aborts ONLY pre-halt request 1 with ZX_ERR_IO_REFUSED and preserves
  //    parked request 2.
  ASSERT_TRUE(dci->EndpointClearStall({kOutEp}).is_ok());
  dev_handler.ExpectOnCompletion([](const fendpoint::EndpointOnCompletionRequest& event) {
    ASSERT_EQ(event.completion().size(), 1u);
    EXPECT_EQ(event.completion()[0].status(), ZX_ERR_IO_REFUSED);
    EXPECT_EQ(event.completion()[0].transfer_size(), 0u);
    ExpectCompletionVmoId(event.completion()[0], 1UL);
  });
  ASSERT_TRUE(dev_ep.HandleOneEvent(dev_handler).ok());

  // 6. A subsequent host transfer completes against parked device request 2.
  ASSERT_NO_FATAL_FAILURE(QueueBulkVmoRequest(host_ep, 1, kDataSize));
  host_handler.ExpectOnCompletion(EndpointHandler::ExpectOnCompletionVmo(kDataSize));
  dev_handler.ExpectOnCompletion([kDataSize](const fendpoint::EndpointOnCompletionRequest& event) {
    ASSERT_EQ(event.completion().size(), 1u);
    EXPECT_EQ(event.completion()[0].status(), ZX_OK);
    EXPECT_EQ(event.completion()[0].transfer_size(), kDataSize);
    ExpectCompletionVmoId(event.completion()[0], 2UL);
  });
  ASSERT_TRUE(host_ep.HandleOneEvent(host_handler).ok());
  ASSERT_TRUE(dev_ep.HandleOneEvent(dev_handler).ok());
  for (size_t i = 0; i < kDataSize; ++i) {
    EXPECT_EQ((*dev_ptr2)[i], static_cast<uint8_t>(0x30 + i));
  }

  // 7. Reconfiguring a stalled endpoint via ConfigureEndpoint clears stall, aborts pre-halt
  //    request 1 with ZX_ERR_IO_REFUSED, and resumes parked request 2.
  ASSERT_NO_FATAL_FAILURE(QueueBulkVmoRequest(dev_ep, 1, kDataSize));
  ASSERT_NO_FATAL_FAILURE(FenceEndpoint(dev_ep));
  ASSERT_TRUE(dci->EndpointSetStall({kOutEp}).is_ok());
  ASSERT_NO_FATAL_FAILURE(QueueBulkVmoRequest(dev_ep, 2, kDataSize));
  ASSERT_NO_FATAL_FAILURE(FenceEndpoint(dev_ep));
  {
    fuchsia_hardware_usb_descriptor::UsbEndpointDescriptor ep_desc;
    ep_desc.b_endpoint_address(kOutEp).w_max_packet_size(kMaxPacketSize);
    ASSERT_TRUE(dci->ConfigureEndpoint({ep_desc, {}}).is_ok());
  }
  dev_handler.ExpectOnCompletion([](const fendpoint::EndpointOnCompletionRequest& event) {
    ASSERT_EQ(event.completion().size(), 1u);
    EXPECT_EQ(event.completion()[0].status(), ZX_ERR_IO_REFUSED);
    ExpectCompletionVmoId(event.completion()[0], 1UL);
  });
  ASSERT_TRUE(dev_ep.HandleOneEvent(dev_handler).ok());

  ASSERT_NO_FATAL_FAILURE(QueueBulkVmoRequest(host_ep, 1, kDataSize));
  host_handler.ExpectOnCompletion(EndpointHandler::ExpectOnCompletionVmo(kDataSize));
  dev_handler.ExpectOnCompletion([kDataSize](const fendpoint::EndpointOnCompletionRequest& event) {
    ASSERT_EQ(event.completion().size(), 1u);
    EXPECT_EQ(event.completion()[0].status(), ZX_OK);
    EXPECT_EQ(event.completion()[0].transfer_size(), kDataSize);
    ExpectCompletionVmoId(event.completion()[0], 2UL);
  });
  ASSERT_TRUE(host_ep.HandleOneEvent(host_handler).ok());
  ASSERT_TRUE(dev_ep.HandleOneEvent(dev_handler).ok());

  // 8. EndpointSetStall cancels an already-queued host request with ZX_ERR_IO_REFUSED.
  ASSERT_NO_FATAL_FAILURE(QueueBulkVmoRequest(host_ep, 1, kDataSize));
  ASSERT_NO_FATAL_FAILURE(FenceEndpoint(host_ep));
  ASSERT_TRUE(dci->EndpointSetStall({kOutEp}).is_ok());
  host_handler.ExpectOnCompletion([](const fendpoint::EndpointOnCompletionRequest& event) {
    ASSERT_EQ(event.completion().size(), 1u);
    EXPECT_EQ(event.completion()[0].status(), ZX_ERR_IO_REFUSED);
    EXPECT_EQ(event.completion()[0].transfer_size(), 0u);
  });
  ASSERT_TRUE(host_ep.HandleOneEvent(host_handler).ok());
  ASSERT_TRUE(dci->EndpointClearStall({kOutEp}).is_ok());
}

TEST_F(UsbVirtualBusTest, CancelAllAndDisableEndpointStatusContractTest) {
  EnableAndConnect();

  constexpr uint8_t kOutEp = 0x01;
  constexpr size_t kDataSize = 16;

  auto hci_client = driver_test().Connect<fhci::UsbHciService::Device>();
  ASSERT_TRUE(hci_client.is_ok());
  auto dci_client = driver_test().Connect<fdci::UsbDciService::Device>();
  ASSERT_TRUE(dci_client.is_ok());
  fidl::SyncClient<fdci::UsbDci> dci(std::move(*dci_client));

  auto [host_ep_client, host_ep_server] = fidl::Endpoints<fendpoint::Endpoint>::Create();
  {
    auto res = fidl::WireCall(*hci_client)->ConnectToEndpoint(0, kOutEp, std::move(host_ep_server));
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_ok());
  }
  fidl::SyncClient<fendpoint::Endpoint> host_ep(std::move(host_ep_client));

  auto [dev_ep_client, dev_ep_server] = fidl::Endpoints<fendpoint::Endpoint>::Create();
  {
    auto res = dci->ConnectToEndpoint({kOutEp, std::move(dev_ep_server)});
    ASSERT_TRUE(res.is_ok()) << res.error_value().FormatDescription();
  }
  fidl::SyncClient<fendpoint::Endpoint> dev_ep(std::move(dev_ep_client));

  ASSERT_TRUE(RegisterVmo(host_ep, kDataSize, 1).is_ok());
  ASSERT_TRUE(RegisterVmo(dev_ep, kDataSize, 1).is_ok());
  ASSERT_TRUE(RegisterVmo(dev_ep, kDataSize, 2).is_ok());

  EndpointHandler host_handler;
  EndpointHandler dev_handler;

  // 1. UsbDci.CancelAll completes device request with ZX_ERR_IO_REFUSED.
  ASSERT_NO_FATAL_FAILURE(QueueBulkVmoRequest(dev_ep, 1, kDataSize));
  ASSERT_NO_FATAL_FAILURE(FenceEndpoint(dev_ep));
  ASSERT_TRUE(dci->CancelAll({kOutEp}).is_ok());
  dev_handler.ExpectOnCompletion([](const fendpoint::EndpointOnCompletionRequest& event) {
    ASSERT_EQ(event.completion().size(), 1u);
    EXPECT_EQ(event.completion()[0].status(), ZX_ERR_IO_REFUSED);
  });
  ASSERT_TRUE(dev_ep.HandleOneEvent(dev_handler).ok());

  // 2. Endpoint.CancelAll on device while stalled drains both pre-halt and parked requests in FIFO
  //    order with ZX_ERR_CANCELED, leaving a subsequent EndpointClearStall with nothing to abort.
  ASSERT_NO_FATAL_FAILURE(QueueBulkVmoRequest(dev_ep, 1, kDataSize));
  ASSERT_NO_FATAL_FAILURE(FenceEndpoint(dev_ep));
  ASSERT_TRUE(dci->EndpointSetStall({kOutEp}).is_ok());
  ASSERT_NO_FATAL_FAILURE(QueueBulkVmoRequest(dev_ep, 2, kDataSize));
  ASSERT_NO_FATAL_FAILURE(FenceEndpoint(dev_ep));
  ASSERT_TRUE(dev_ep->CancelAll().is_ok());
  dev_handler.ExpectOnCompletion([](const fendpoint::EndpointOnCompletionRequest& event) {
    ASSERT_EQ(event.completion().size(), 1u);
    EXPECT_EQ(event.completion()[0].status(), ZX_ERR_CANCELED);
    ExpectCompletionVmoId(event.completion()[0], 1UL);
  });
  ASSERT_TRUE(dev_ep.HandleOneEvent(dev_handler).ok());
  dev_handler.ExpectOnCompletion([](const fendpoint::EndpointOnCompletionRequest& event) {
    ASSERT_EQ(event.completion().size(), 1u);
    EXPECT_EQ(event.completion()[0].status(), ZX_ERR_CANCELED);
    ExpectCompletionVmoId(event.completion()[0], 2UL);
  });
  ASSERT_TRUE(dev_ep.HandleOneEvent(dev_handler).ok());
  ASSERT_TRUE(dci->EndpointClearStall({kOutEp}).is_ok());

  // 3. Endpoint.CancelAll on host completes with ZX_ERR_CANCELED.
  ASSERT_NO_FATAL_FAILURE(QueueBulkVmoRequest(host_ep, 1, kDataSize));
  ASSERT_NO_FATAL_FAILURE(FenceEndpoint(host_ep));
  ASSERT_TRUE(host_ep->CancelAll().is_ok());
  host_handler.ExpectOnCompletion([](const fendpoint::EndpointOnCompletionRequest& event) {
    ASSERT_EQ(event.completion().size(), 1u);
    EXPECT_EQ(event.completion()[0].status(), ZX_ERR_CANCELED);
  });
  ASSERT_TRUE(host_ep.HandleOneEvent(host_handler).ok());

  // 4. UsbDci.DisableEndpoint drains pre-halt and parked device requests in FIFO order with
  //    ZX_ERR_IO_NOT_PRESENT, clears stall, and rejects EP0 / invalid endpoint addresses.
  ASSERT_NO_FATAL_FAILURE(QueueBulkVmoRequest(dev_ep, 1, kDataSize));
  ASSERT_NO_FATAL_FAILURE(FenceEndpoint(dev_ep));
  ASSERT_TRUE(dci->EndpointSetStall({kOutEp}).is_ok());
  ASSERT_NO_FATAL_FAILURE(QueueBulkVmoRequest(dev_ep, 2, kDataSize));
  ASSERT_NO_FATAL_FAILURE(FenceEndpoint(dev_ep));
  ASSERT_TRUE(dci->DisableEndpoint({kOutEp}).is_ok());
  dev_handler.ExpectOnCompletion([](const fendpoint::EndpointOnCompletionRequest& event) {
    ASSERT_EQ(event.completion().size(), 1u);
    EXPECT_EQ(event.completion()[0].status(), ZX_ERR_IO_NOT_PRESENT);
    ExpectCompletionVmoId(event.completion()[0], 1UL);
  });
  ASSERT_TRUE(dev_ep.HandleOneEvent(dev_handler).ok());
  dev_handler.ExpectOnCompletion([](const fendpoint::EndpointOnCompletionRequest& event) {
    ASSERT_EQ(event.completion().size(), 1u);
    EXPECT_EQ(event.completion()[0].status(), ZX_ERR_IO_NOT_PRESENT);
    ExpectCompletionVmoId(event.completion()[0], 2UL);
  });
  ASSERT_TRUE(dev_ep.HandleOneEvent(dev_handler).ok());

  // Confirm stall was actually cleared and DisableEndpoint leaves a queued host request intact.
  ASSERT_NO_FATAL_FAILURE(QueueBulkVmoRequest(host_ep, 1, kDataSize));
  ASSERT_NO_FATAL_FAILURE(FenceEndpoint(host_ep));
  ASSERT_TRUE(dci->DisableEndpoint({kOutEp}).is_ok());
  ASSERT_NO_FATAL_FAILURE(FenceEndpoint(host_ep));
  {
    zx_signals_t observed = 0;
    EXPECT_EQ(host_ep.client_end().channel().wait_one(ZX_CHANNEL_READABLE,
                                                      zx::time::infinite_past(), &observed),
              ZX_ERR_TIMED_OUT);
  }
  ASSERT_NO_FATAL_FAILURE(QueueBulkVmoRequest(dev_ep, 1, kDataSize));
  host_handler.ExpectOnCompletion(EndpointHandler::ExpectOnCompletionVmo(kDataSize));
  dev_handler.ExpectOnCompletion([kDataSize](const fendpoint::EndpointOnCompletionRequest& event) {
    ASSERT_EQ(event.completion().size(), 1u);
    EXPECT_EQ(event.completion()[0].status(), ZX_OK);
    EXPECT_EQ(event.completion()[0].transfer_size(), kDataSize);
    ExpectCompletionVmoId(event.completion()[0], 1UL);
  });
  ASSERT_TRUE(host_ep.HandleOneEvent(host_handler).ok());
  ASSERT_TRUE(dev_ep.HandleOneEvent(dev_handler).ok());

  for (uint8_t invalid_ep : {uint8_t{0x00}, uint8_t{0x80}, uint8_t{0x11}}) {
    auto res = dci->DisableEndpoint({invalid_ep});
    ASSERT_TRUE(res.is_error());
    ASSERT_TRUE(res.error_value().is_domain_error()) << res.error_value().FormatDescription();
    EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_INVALID_ARGS);
  }

  // 5. Bus Disconnect while stalled drains pre-halt and parked device requests in FIFO order with
  //    ZX_ERR_IO_NOT_PRESENT, and closing a stalled endpoint channel cleans up halted_reqs_
  //    cleanly.
  ASSERT_NO_FATAL_FAILURE(QueueBulkVmoRequest(dev_ep, 1, kDataSize));
  ASSERT_NO_FATAL_FAILURE(FenceEndpoint(dev_ep));
  ASSERT_TRUE(dci->EndpointSetStall({kOutEp}).is_ok());
  ASSERT_NO_FATAL_FAILURE(QueueBulkVmoRequest(dev_ep, 2, kDataSize));
  ASSERT_NO_FATAL_FAILURE(FenceEndpoint(dev_ep));
  {
    auto disc_res = virtual_bus().sync()->Disconnect();
    ASSERT_TRUE(disc_res.ok());
    ASSERT_EQ(disc_res->status, ZX_OK);
  }
  dev_handler.ExpectOnCompletion([](const fendpoint::EndpointOnCompletionRequest& event) {
    ASSERT_EQ(event.completion().size(), 1u);
    EXPECT_EQ(event.completion()[0].status(), ZX_ERR_IO_NOT_PRESENT);
    ExpectCompletionVmoId(event.completion()[0], 1UL);
  });
  ASSERT_TRUE(dev_ep.HandleOneEvent(dev_handler).ok());
  dev_handler.ExpectOnCompletion([](const fendpoint::EndpointOnCompletionRequest& event) {
    ASSERT_EQ(event.completion().size(), 1u);
    EXPECT_EQ(event.completion()[0].status(), ZX_ERR_IO_NOT_PRESENT);
    ExpectCompletionVmoId(event.completion()[0], 2UL);
  });
  ASSERT_TRUE(dev_ep.HandleOneEvent(dev_handler).ok());

  // Reconnect, stall with a pre-halt request, drop the device endpoint channel, rebind dev_ep2,
  // and call EndpointClearStall before teardown to prove peer close alone drained halted_reqs_.
  {
    auto conn_res = virtual_bus().sync()->Connect();
    ASSERT_TRUE(conn_res.ok());
    ASSERT_EQ(conn_res->status, ZX_OK);
  }
  ASSERT_NO_FATAL_FAILURE(QueueBulkVmoRequest(dev_ep, 1, kDataSize));
  ASSERT_NO_FATAL_FAILURE(FenceEndpoint(dev_ep));
  ASSERT_TRUE(dci->EndpointSetStall({kOutEp}).is_ok());
  dev_ep = {};

  fidl::SyncClient<fendpoint::Endpoint> dev_ep2;
  driver_test().runtime().RunUntil([&] {
    auto [client_end, server_end] = fidl::Endpoints<fendpoint::Endpoint>::Create();
    auto res = dci->ConnectToEndpoint({kOutEp, std::move(server_end)});
    if (res.is_ok()) {
      dev_ep2.Bind(std::move(client_end));
      return true;
    }
    return false;
  });

  ASSERT_TRUE(dci->EndpointClearStall({kOutEp}).is_ok());
  ASSERT_NO_FATAL_FAILURE(FenceEndpoint(dev_ep2));
  {
    zx_signals_t observed = 0;
    EXPECT_EQ(dev_ep2.client_end().channel().wait_one(ZX_CHANNEL_READABLE,
                                                      zx::time::infinite_past(), &observed),
              ZX_ERR_TIMED_OUT);
  }
}

TEST_F(UsbVirtualBusTest, UsbHciControlInOutAndValidationTest) {
  EnableAndConnect();

  auto hci_client_end = driver_test().Connect<fhci::UsbHciService::Device>();
  ASSERT_TRUE(hci_client_end.is_ok());
  fidl::SyncClient<fhci::UsbHci> hci_client(std::move(*hci_client_end));

  // IN control transfer succeeds and returns FakeDci's payload.
  {
    constexpr uint16_t kInLen = 8;
    driver_test().RunInEnvironmentTypeContext(
        [](TestEnvironment& env) { env.dci_.ExpectControl(); });
    auto res = hci_client->Control({{
        .device_id = 0,
        .setup = fdescriptor::UsbSetup()
                     .bm_request_type(kStandardDeviceIn)
                     .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor))
                     .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
                     .w_index(0)
                     .w_length(kInLen),
        .write = {},
    }});
    ASSERT_TRUE(res.is_ok()) << res.error_value().FormatDescription();
    ASSERT_EQ(res->read().size(), kInLen);
    for (uint8_t i = 0; i < kInLen; ++i) {
      EXPECT_EQ(res->read()[i], i);
    }
  }

  // OUT control transfer forwards payload to FakeDci and returns empty read data.
  {
    const std::vector<uint8_t> kOutData = {0x10, 0x20, 0x30, 0x40};
    driver_test().RunInEnvironmentTypeContext(
        [](TestEnvironment& env) { env.dci_.ExpectControl(); });
    auto res = hci_client->Control({{
        .device_id = 0,
        .setup = fdescriptor::UsbSetup()
                     .bm_request_type(kStandardDeviceOut)
                     .b_request(0xFF)
                     .w_value(1)
                     .w_index(0)
                     .w_length(static_cast<uint16_t>(kOutData.size())),
        .write = kOutData,
    }});
    ASSERT_TRUE(res.is_ok()) << res.error_value().FormatDescription();
    EXPECT_TRUE(res->read().empty());
    driver_test().RunInEnvironmentTypeContext(
        [&](TestEnvironment& env) { EXPECT_EQ(env.dci_.last_control_write(), kOutData); });
  }

  // Validation errors: invalid device_id, IN with write data, OUT with mismatched write size.
  {
    auto res = hci_client->Control({{
        .device_id = 1,
        .setup = fdescriptor::UsbSetup().bm_request_type(kStandardDeviceIn).w_length(0),
        .write = {},
    }});
    ASSERT_TRUE(res.is_error());
    ASSERT_TRUE(res.error_value().is_domain_error());
    EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_INVALID_ARGS);
  }
  {
    auto res = hci_client->Control({{
        .device_id = 0,
        .setup = fdescriptor::UsbSetup().bm_request_type(kStandardDeviceIn).w_length(4),
        .write = {1, 2, 3, 4},
    }});
    ASSERT_TRUE(res.is_error());
    ASSERT_TRUE(res.error_value().is_domain_error());
    EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_INVALID_ARGS);
  }
  {
    auto res = hci_client->Control({{
        .device_id = 0,
        .setup = fdescriptor::UsbSetup().bm_request_type(kStandardDeviceOut).w_length(4),
        .write = {1, 2},
    }});
    ASSERT_TRUE(res.is_error());
    ASSERT_TRUE(res.error_value().is_domain_error());
    EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_INVALID_ARGS);
  }

  // Disconnected bus rejects Control with ZX_ERR_IO_NOT_PRESENT.
  {
    auto disc_res = virtual_bus().sync()->Disconnect();
    ASSERT_TRUE(disc_res.ok());
    ASSERT_EQ(disc_res->status, ZX_OK);

    auto res = hci_client->Control({{
        .device_id = 0,
        .setup = fdescriptor::UsbSetup().bm_request_type(kStandardDeviceIn).w_length(0),
        .write = {},
    }});
    ASSERT_TRUE(res.is_error());
    ASSERT_TRUE(res.error_value().is_domain_error());
    EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_IO_NOT_PRESENT);
  }
}

TEST_F(UsbVirtualBusTest, UsbHciControlCanceledByUsbHciCancelAllTest) {
  EnableAndConnect();

  auto hci_client_end = driver_test().Connect<fhci::UsbHciService::Device>();
  ASSERT_TRUE(hci_client_end.is_ok());
  fidl::Client<fhci::UsbHci> hci_client(std::move(*hci_client_end),
                                        fdf::Dispatcher::GetCurrent()->async_dispatcher());

  constexpr uint16_t kInLen = 8;
  bool control_done = false;
  zx_status_t control_status = ZX_OK;
  hci_client
      ->Control({{
          .device_id = 0,
          .setup = fdescriptor::UsbSetup()
                       .bm_request_type(kStandardDeviceIn)
                       .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor))
                       .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
                       .w_index(0)
                       .w_length(kInLen),
          .write = {},
      }})
      .ThenExactlyOnce([&](fidl::Result<fhci::UsbHci::Control>& result) {
        if (result.is_error() && result.error_value().is_domain_error()) {
          control_status = result.error_value().domain_error();
        } else if (result.is_error()) {
          ADD_FAILURE() << result.error_value().FormatDescription();
          control_status = result.error_value().framework_error().status();
        } else {
          ADD_FAILURE() << "Expected Control to fail with ZX_ERR_CANCELED";
        }
        control_done = true;
      });

  // Wait for FakeDci to receive and park the Control call.
  libsync::Completion* wait = nullptr;
  driver_test().RunInEnvironmentTypeContext(
      [&wait](TestEnvironment& env) { wait = &env.dci_.wait_for_control(); });
  wait->Wait();

  // Cancelling a non-EP0 endpoint must not cancel the in-flight EP0 control transfer.
  driver_test().RunInDriverContext([](UsbVirtualBus& driver) {
    ASSERT_NE(driver.host(), nullptr);
    EXPECT_EQ(driver.host()->UsbHciCancelAll(0, 1), ZX_OK);
  });
  driver_test().runtime().RunUntilIdle();
  EXPECT_FALSE(control_done);

  // Cancelling EP0 must reply to the in-flight Control completer with ZX_ERR_CANCELED.
  driver_test().RunInDriverContext([](UsbVirtualBus& driver) {
    ASSERT_NE(driver.host(), nullptr);
    EXPECT_EQ(driver.host()->UsbHciCancelAll(0, 0), ZX_OK);
  });
  driver_test().runtime().RunUntil([&] { return control_done; });
  EXPECT_EQ(control_status, ZX_ERR_CANCELED);

  // A late reply from FakeDci for the cancelled transfer must be safely ignored.
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.dci_.ReplyStoredControl(std::vector<uint8_t>(kInLen, 0x5A));
  });

  // A subsequent control transfer must still succeed.
  bool second_done = false;
  std::vector<uint8_t> second_read;
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) { env.dci_.ExpectControl(); });
  hci_client
      ->Control({{
          .device_id = 0,
          .setup = fdescriptor::UsbSetup()
                       .bm_request_type(kStandardDeviceIn)
                       .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor))
                       .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
                       .w_index(0)
                       .w_length(kInLen),
          .write = {},
      }})
      .ThenExactlyOnce([&](fidl::Result<fhci::UsbHci::Control>& result) {
        EXPECT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
        if (result.is_ok()) {
          second_read = std::move(result->read());
        }
        second_done = true;
      });
  driver_test().runtime().RunUntil([&] { return second_done; });
  ASSERT_EQ(second_read.size(), kInLen);
  for (uint8_t i = 0; i < kInLen; ++i) {
    EXPECT_EQ(second_read[i], i);
  }
}

TEST_F(UsbVirtualBusTest, UsbHciControlCanceledOnDisconnectTest) {
  EnableAndConnect();

  auto hci_client_end = driver_test().Connect<fhci::UsbHciService::Device>();
  ASSERT_TRUE(hci_client_end.is_ok());
  fidl::Client<fhci::UsbHci> hci_client(std::move(*hci_client_end),
                                        fdf::Dispatcher::GetCurrent()->async_dispatcher());

  bool control_done = false;
  zx_status_t control_status = ZX_OK;
  hci_client
      ->Control({{
          .device_id = 0,
          .setup = fdescriptor::UsbSetup().bm_request_type(kStandardDeviceIn).w_length(8),
          .write = {},
      }})
      .ThenExactlyOnce([&](fidl::Result<fhci::UsbHci::Control>& result) {
        if (result.is_error() && result.error_value().is_domain_error()) {
          control_status = result.error_value().domain_error();
        } else if (result.is_error()) {
          ADD_FAILURE() << result.error_value().FormatDescription();
          control_status = result.error_value().framework_error().status();
        } else {
          ADD_FAILURE() << "Expected Control to fail with ZX_ERR_IO_NOT_PRESENT";
        }
        control_done = true;
      });

  libsync::Completion* wait = nullptr;
  driver_test().RunInEnvironmentTypeContext(
      [&wait](TestEnvironment& env) { wait = &env.dci_.wait_for_control(); });
  wait->Wait();

  auto disc_res = virtual_bus().sync()->Disconnect();
  ASSERT_TRUE(disc_res.ok());
  ASSERT_EQ(disc_res->status, ZX_OK);

  driver_test().runtime().RunUntil([&] { return control_done; });
  EXPECT_EQ(control_status, ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(UsbVirtualBusTest, UsbHciControlCanceledOnDisableTest) {
  EnableAndConnect();

  auto hci_client_end = driver_test().Connect<fhci::UsbHciService::Device>();
  ASSERT_TRUE(hci_client_end.is_ok());
  fidl::Client<fhci::UsbHci> hci_client(std::move(*hci_client_end),
                                        fdf::Dispatcher::GetCurrent()->async_dispatcher());

  bool control_done = false;
  zx_status_t control_status = ZX_OK;
  hci_client
      ->Control({{
          .device_id = 0,
          .setup = fdescriptor::UsbSetup().bm_request_type(kStandardDeviceIn).w_length(8),
          .write = {},
      }})
      .ThenExactlyOnce([&](fidl::Result<fhci::UsbHci::Control>& result) {
        if (result.is_error() && result.error_value().is_domain_error()) {
          control_status = result.error_value().domain_error();
        } else if (result.is_error()) {
          ADD_FAILURE() << result.error_value().FormatDescription();
          control_status = result.error_value().framework_error().status();
        } else {
          ADD_FAILURE() << "Expected Control to fail with ZX_ERR_IO_NOT_PRESENT";
        }
        control_done = true;
      });

  libsync::Completion* wait = nullptr;
  driver_test().RunInEnvironmentTypeContext(
      [&wait](TestEnvironment& env) { wait = &env.dci_.wait_for_control(); });
  wait->Wait();

  auto disable_res = virtual_bus().sync()->Disable();
  ASSERT_TRUE(disable_res.ok());
  ASSERT_EQ(disable_res->status, ZX_OK);

  driver_test().runtime().RunUntil([&] { return control_done; });
  EXPECT_EQ(control_status, ZX_ERR_IO_NOT_PRESENT);
}

TEST_F(UsbVirtualBusTest, UsbHciCancelControlValidationAndIdleTest) {
  EnableAndConnect();

  auto hci_client_end = driver_test().Connect<fhci::UsbHciService::Device>();
  ASSERT_TRUE(hci_client_end.is_ok());
  fidl::SyncClient<fhci::UsbHci> hci_client(std::move(*hci_client_end));

  // Invalid device_id is rejected with ZX_ERR_INVALID_ARGS.
  {
    auto res = hci_client->CancelControl({{.device_id = 1}});
    ASSERT_TRUE(res.is_error());
    ASSERT_TRUE(res.error_value().is_domain_error()) << res.error_value().FormatDescription();
    EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_INVALID_ARGS);
  }

  // Calling CancelControl when no control transfers are pending is a no-op returning ZX_OK.
  {
    auto res = hci_client->CancelControl({{.device_id = 0}});
    ASSERT_TRUE(res.is_ok()) << res.error_value().FormatDescription();
  }

  // Disconnected bus rejects CancelControl with ZX_ERR_IO_NOT_PRESENT.
  {
    auto disc_res = virtual_bus().sync()->Disconnect();
    ASSERT_TRUE(disc_res.ok());
    ASSERT_EQ(disc_res->status, ZX_OK);

    auto res = hci_client->CancelControl({{.device_id = 0}});
    ASSERT_TRUE(res.is_error());
    ASSERT_TRUE(res.error_value().is_domain_error()) << res.error_value().FormatDescription();
    EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_IO_NOT_PRESENT);
  }
}

TEST_F(UsbVirtualBusTest, UsbHciCancelControlCancelsPendingControlBeforeReplyingTest) {
  EnableAndConnect();

  auto hci_client_end = driver_test().Connect<fhci::UsbHciService::Device>();
  ASSERT_TRUE(hci_client_end.is_ok());
  fidl::Client<fhci::UsbHci> hci_client(std::move(*hci_client_end),
                                        fdf::Dispatcher::GetCurrent()->async_dispatcher());

  constexpr uint16_t kInLen = 8;
  bool control_done = false;
  bool cancel_done = false;
  bool control_completed_before_cancel = false;
  zx_status_t control_status = ZX_OK;

  hci_client
      ->Control({{
          .device_id = 0,
          .setup = fdescriptor::UsbSetup()
                       .bm_request_type(kStandardDeviceIn)
                       .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor))
                       .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
                       .w_index(0)
                       .w_length(kInLen),
          .write = {},
      }})
      .ThenExactlyOnce([&](fidl::Result<fhci::UsbHci::Control>& result) {
        if (result.is_error() && result.error_value().is_domain_error()) {
          control_status = result.error_value().domain_error();
        } else if (result.is_error()) {
          ADD_FAILURE() << result.error_value().FormatDescription();
          control_status = result.error_value().framework_error().status();
        } else {
          ADD_FAILURE() << "Expected Control to fail with ZX_ERR_CANCELED";
        }
        control_done = true;
      });

  // Wait for FakeDci to receive and park the Control call.
  libsync::Completion* wait = nullptr;
  driver_test().RunInEnvironmentTypeContext(
      [&wait](TestEnvironment& env) { wait = &env.dci_.wait_for_control(); });
  wait->Wait();

  // CancelControl over FIDL must reply ZX_ERR_CANCELED to the pending Control call strictly
  // before replying ZX_OK to CancelControl.
  hci_client->CancelControl({{.device_id = 0}})
      .ThenExactlyOnce([&](fidl::Result<fhci::UsbHci::CancelControl>& result) {
        EXPECT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
        control_completed_before_cancel = control_done;
        cancel_done = true;
      });

  driver_test().runtime().RunUntil([&] { return control_done && cancel_done; });
  EXPECT_EQ(control_status, ZX_ERR_CANCELED);
  EXPECT_TRUE(control_completed_before_cancel);

  // A late reply from FakeDci for the cancelled transfer must be safely ignored.
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) {
    env.dci_.ReplyStoredControl(std::vector<uint8_t>(kInLen, 0x5A));
  });

  // A subsequent control transfer must still succeed.
  bool second_done = false;
  std::vector<uint8_t> second_read;
  driver_test().RunInEnvironmentTypeContext([](TestEnvironment& env) { env.dci_.ExpectControl(); });
  hci_client
      ->Control({{
          .device_id = 0,
          .setup = fdescriptor::UsbSetup()
                       .bm_request_type(kStandardDeviceIn)
                       .b_request(fidl::ToUnderlying(fdescriptor::StandardRequest::kGetDescriptor))
                       .w_value(usb_descriptor_w_value(fdescriptor::DescriptorType::kDevice))
                       .w_index(0)
                       .w_length(kInLen),
          .write = {},
      }})
      .ThenExactlyOnce([&](fidl::Result<fhci::UsbHci::Control>& result) {
        EXPECT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
        if (result.is_ok()) {
          second_read = std::move(result->read());
        }
        second_done = true;
      });
  driver_test().runtime().RunUntil([&] { return second_done; });
  ASSERT_EQ(second_read.size(), kInLen);
  for (uint8_t i = 0; i < kInLen; ++i) {
    EXPECT_EQ(second_read[i], i);
  }
}

}  // namespace
}  // namespace usb_virtual_bus
