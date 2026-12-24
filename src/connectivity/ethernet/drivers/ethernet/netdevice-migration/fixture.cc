// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/connectivity/ethernet/drivers/ethernet/netdevice-migration/fixture.h"

#include <fidl/fuchsia.net/cpp/wire_types.h>
#include <lib/async/cpp/task.h>
#include <lib/component/incoming/cpp/constants.h>
#include <lib/driver/testing/cpp/driver_runtime.h>
#include <lib/driver/testing/cpp/test_node.h>
#include <lib/zx/clock.h>
#include <zircon/assert.h>
#include <zircon/errors.h>

#include <algorithm>
#include <iterator>
#include <memory>
#include <numeric>
#include <string>

#include "src/lib/fxl/strings/string_printf.h"
#include "src/lib/testing/predicates/status.h"

namespace netdevice_migration_testing {

FakeNetworkDeviceIfc::~FakeNetworkDeviceIfc() {
  ZX_ASSERT_MSG(dispatcher_->get() == nullptr,
                "FakeNetworkDeviceIfc::Shutdown() must be called before destruction");
}

fdf::ClientEnd<netdev::NetworkDeviceIfc> FakeNetworkDeviceIfc::Serve() {
  ZX_ASSERT_MSG(dispatcher_->get() == nullptr,
                "FakeNetworkDeviceIfc::Serve() must not be called again before Shutdown()");
  fdf_testing::DriverRuntime* runtime = fdf_testing::DriverRuntime::GetInstance();
  ZX_ASSERT_MSG(runtime != nullptr, "DriverRuntime must be active to serve fake");
  dispatcher_ = runtime->StartBackgroundDispatcher();

  auto [client, server] = fdf::Endpoints<netdev::NetworkDeviceIfc>::Create();
  fdf::BindServer(dispatcher_->get(), std::move(server), this);
  return std::move(client);
}

void FakeNetworkDeviceIfc::Shutdown() {
  if (fdf_dispatcher_t* dispatcher = dispatcher_->get(); dispatcher != nullptr) {
    dispatcher_ = {};
    fdf_testing::DriverRuntime* runtime = fdf_testing::DriverRuntime::GetInstance();
    ZX_ASSERT_MSG(runtime != nullptr, "DriverRuntime must be active to shut down fake");
    runtime->ShutdownBackgroundDispatcher(dispatcher, [] {});
  }
}

zx_status_t FakeNetworkDeviceIfc::SyncDispatcher(zx::time deadline) {
  if (dispatcher_->get() == nullptr) {
    return ZX_OK;
  }
  auto synced = std::make_shared<libsync::Completion>();
  if (zx_status_t status =
          async::PostTask(dispatcher_->async_dispatcher(), [synced] { synced->Signal(); });
      status != ZX_OK) {
    return status;
  }
  return synced->Wait(deadline);
}

zx_status_t FakeNetworkDeviceIfc::DrainDispatcher(zx::time deadline) {
  if (dispatcher_->get() == nullptr) {
    return ZX_OK;
  }
  auto sample_on_dispatcher = [&] -> zx::result<size_t> {
    struct State {
      libsync::Completion done;
      size_t calls = 0;
    };
    auto state = std::make_shared<State>();
    if (zx_status_t status = async::PostTask(dispatcher_->async_dispatcher(),
                                             [this, state] {
                                               state->calls = total_calls();
                                               state->done.Signal();
                                             });
        status != ZX_OK) {
      return zx::error(status);
    }
    if (zx_status_t status = state->done.Wait(deadline); status != ZX_OK) {
      return zx::error(status);
    }
    return zx::ok(state->calls);
  };

  zx::result<size_t> prev = sample_on_dispatcher();
  if (prev.is_error()) {
    return prev.status_value();
  }
  for (;;) {
    zx::result<size_t> cur = sample_on_dispatcher();
    if (cur.is_error()) {
      return cur.status_value();
    }
    if (*cur == *prev) {
      return ZX_OK;
    }
    if (zx::clock::get_monotonic() >= deadline) {
      return ZX_ERR_TIMED_OUT;
    }
    prev = cur;
  }
}

void FakeNetworkDeviceIfc::PortStatusChanged(
    netdev::wire::NetworkDeviceIfcPortStatusChangedRequest* request, fdf::Arena& arena,
    PortStatusChangedCompleter::Sync& completer) {
  std::scoped_lock lock(lock_);
  ++total_calls_;
  ++port_status_changed_calls_;
  if (!port_status_changed_handler_) {
    ADD_FAILURE() << "Unexpected NetworkDeviceIfc::PortStatusChanged call";
    return;
  }
  port_status_changed_handler_(request);
}

void FakeNetworkDeviceIfc::AddPort(netdev::wire::NetworkDeviceIfcAddPortRequest* request,
                                   fdf::Arena& arena, AddPortCompleter::Sync& completer) {
  std::scoped_lock lock(lock_);
  ++total_calls_;
  ++add_port_calls_;
  if (!add_port_handler_) {
    ADD_FAILURE() << "Unexpected NetworkDeviceIfc::AddPort call";
    completer.buffer(arena).Reply(ZX_ERR_BAD_STATE);
    return;
  }
  add_port_handler_(request, arena, completer);
}

void FakeNetworkDeviceIfc::RemovePort(netdev::wire::NetworkDeviceIfcRemovePortRequest* request,
                                      fdf::Arena& arena, RemovePortCompleter::Sync& completer) {
  std::scoped_lock lock(lock_);
  ++total_calls_;
  ADD_FAILURE() << "Unexpected NetworkDeviceIfc::RemovePort call";
}

void FakeNetworkDeviceIfc::CompleteRx(netdev::wire::NetworkDeviceIfcCompleteRxRequest* request,
                                      fdf::Arena& arena, CompleteRxCompleter::Sync& completer) {
  std::scoped_lock lock(lock_);
  ++total_calls_;
  ++complete_rx_calls_;
  if (!complete_rx_handler_) {
    ADD_FAILURE() << "Unexpected NetworkDeviceIfc::CompleteRx call";
    return;
  }
  complete_rx_handler_(request);
}

void FakeNetworkDeviceIfc::CompleteTx(netdev::wire::NetworkDeviceIfcCompleteTxRequest* request,
                                      fdf::Arena& arena, CompleteTxCompleter::Sync& completer) {
  std::scoped_lock lock(lock_);
  ++total_calls_;
  ++complete_tx_calls_;
  if (!complete_tx_handler_) {
    ADD_FAILURE() << "Unexpected NetworkDeviceIfc::CompleteTx call";
    return;
  }
  complete_tx_handler_(request);
}

void FakeNetworkDeviceIfc::DelegateRxLease(
    netdev::wire::NetworkDeviceIfcDelegateRxLeaseRequest* request, fdf::Arena& arena,
    DelegateRxLeaseCompleter::Sync& completer) {
  std::scoped_lock lock(lock_);
  ++total_calls_;
  ADD_FAILURE() << "Unexpected NetworkDeviceIfc::DelegateRxLease call";
}

void FakeNetworkDeviceIfc::UpdateRxBufferParams(
    netdev::wire::NetworkDeviceIfcUpdateRxBufferParamsRequest* request, fdf::Arena& arena,
    UpdateRxBufferParamsCompleter::Sync& completer) {
  std::scoped_lock lock(lock_);
  ++total_calls_;
  ADD_FAILURE() << "Unexpected NetworkDeviceIfc::UpdateRxBufferParams call";
  completer.buffer(arena).ReplyError(ZX_ERR_BAD_STATE);
}

void FakeNetworkDeviceIfc::RequestRxSpace(
    netdev::wire::NetworkDeviceIfcRequestRxSpaceRequest* request, fdf::Arena& arena,
    RequestRxSpaceCompleter::Sync& completer) {
  std::scoped_lock lock(lock_);
  ++total_calls_;
  ADD_FAILURE() << "Unexpected NetworkDeviceIfc::RequestRxSpace call";
}

void FakeNetworkDeviceIfc::AttachInterfaceManagementConnector(
    netdev::wire::NetworkDeviceIfcAttachInterfaceManagementConnectorRequest* request,
    fdf::Arena& arena, AttachInterfaceManagementConnectorCompleter::Sync& completer) {
  std::scoped_lock lock(lock_);
  ++total_calls_;
  ADD_FAILURE() << "Unexpected NetworkDeviceIfc::AttachInterfaceManagementConnector call";
  completer.buffer(arena).ReplyError(ZX_ERR_NOT_SUPPORTED);
}

void FakeNetworkDeviceIfc::SetAddPortHandler(AddPortHandler handler) {
  std::scoped_lock lock(lock_);
  add_port_handler_ = std::move(handler);
}

void FakeNetworkDeviceIfc::SetPortStatusChangedHandler(PortStatusChangedHandler handler) {
  std::scoped_lock lock(lock_);
  port_status_changed_handler_ = std::move(handler);
}

void FakeNetworkDeviceIfc::SetCompleteRxHandler(CompleteRxHandler handler) {
  std::scoped_lock lock(lock_);
  complete_rx_handler_ = std::move(handler);
}

void FakeNetworkDeviceIfc::SetCompleteTxHandler(CompleteTxHandler handler) {
  std::scoped_lock lock(lock_);
  complete_tx_handler_ = std::move(handler);
}

void FakeNetworkDeviceIfc::ClearHandlers() {
  std::scoped_lock lock(lock_);
  add_port_handler_ = nullptr;
  port_status_changed_handler_ = nullptr;
  complete_rx_handler_ = nullptr;
  complete_tx_handler_ = nullptr;
}

size_t FakeNetworkDeviceIfc::total_calls() const {
  std::scoped_lock lock(lock_);
  return total_calls_;
}

size_t FakeNetworkDeviceIfc::add_port_calls() const {
  std::scoped_lock lock(lock_);
  return add_port_calls_;
}

size_t FakeNetworkDeviceIfc::port_status_changed_calls() const {
  std::scoped_lock lock(lock_);
  return port_status_changed_calls_;
}

size_t FakeNetworkDeviceIfc::complete_rx_calls() const {
  std::scoped_lock lock(lock_);
  return complete_rx_calls_;
}

size_t FakeNetworkDeviceIfc::complete_tx_calls() const {
  std::scoped_lock lock(lock_);
  return complete_tx_calls_;
}

void PrintTo(const SetParamCall& call, std::ostream* os) {
  *os << "SetParamCall{.param=" << call.param << ", .value=" << call.value << ", .data=";
  if (!call.data.has_value()) {
    *os << "nullopt";
  } else {
    *os << "vec[" << call.data->size() << "]{";
    for (uint8_t byte : *call.data) {
      *os << fxl::StringPrintf("%02x", byte);
    }
    *os << "}";
  }
  *os << "}";
}

zx_status_t FakeEthernetImpl::EthernetImplQuery(uint32_t options, ethernet_info_t* out_info) {
  std::scoped_lock lock(lock_);
  ++query_calls_;
  EXPECT_EQ(options, 0u);
  if (out_info == nullptr || !info_.has_value()) {
    ADD_FAILURE() << "Unexpected EthernetImplQuery call";
    return ZX_ERR_BAD_STATE;
  }
  *out_info = *info_;
  return ZX_OK;
}

void FakeEthernetImpl::EthernetImplStop() {
  std::scoped_lock lock(lock_);
  ++stop_calls_;
}

zx_status_t FakeEthernetImpl::EthernetImplStart(const ethernet_ifc_protocol_t* ifc) {
  std::scoped_lock lock(lock_);
  ++start_calls_;
  if (!start_handler_) {
    ADD_FAILURE() << "Unexpected EthernetImplStart call";
    return ZX_ERR_BAD_STATE;
  }
  return start_handler_(ifc);
}

void FakeEthernetImpl::EthernetImplQueueTx(uint32_t options, ethernet_netbuf_t* netbuf,
                                           ethernet_impl_queue_tx_callback callback, void* cookie) {
  std::scoped_lock lock(lock_);
  ++queue_tx_calls_;
  if (!queue_tx_handler_) {
    ADD_FAILURE() << "Unexpected EthernetImplQueueTx call";
    if (callback != nullptr && netbuf != nullptr) {
      callback(cookie, ZX_ERR_BAD_STATE, netbuf);
    }
    return;
  }
  queue_tx_handler_(options, netbuf, callback, cookie);
}

zx_status_t FakeEthernetImpl::EthernetImplSetParam(uint32_t param, int32_t value,
                                                   const uint8_t* data_buffer, size_t data_size) {
  std::scoped_lock lock(lock_);
  SetParamCall call{
      .param = param,
      .value = value,
  };
  if (data_buffer != nullptr) {
    call.data.emplace(data_buffer, data_buffer + data_size);
  } else {
    EXPECT_EQ(data_size, 0u);
  }
  set_param_calls_.push_back(std::move(call));
  if (!set_param_handler_) {
    ADD_FAILURE() << "Unexpected EthernetImplSetParam call (param=" << param << ")";
    return ZX_ERR_NOT_SUPPORTED;
  }
  return set_param_handler_(param, value, data_buffer, data_size);
}

void FakeEthernetImpl::EthernetImplGetBti(zx::bti* out_bti) {
  std::scoped_lock lock(lock_);
  ++get_bti_calls_;
  if (out_bti == nullptr || !get_bti_handler_) {
    ADD_FAILURE() << (out_bti == nullptr ? "EthernetImplGetBti called with null out_bti"
                                         : "Unexpected EthernetImplGetBti call");
    return;
  }
  get_bti_handler_(out_bti);
}

void FakeEthernetImpl::SetInfo(ethernet_info_t info) {
  std::scoped_lock lock(lock_);
  info_ = info;
}

void FakeEthernetImpl::SetGetBtiHandler(GetBtiHandler handler) {
  std::scoped_lock lock(lock_);
  get_bti_handler_ = std::move(handler);
}

void FakeEthernetImpl::SetStartHandler(StartHandler handler) {
  std::scoped_lock lock(lock_);
  start_handler_ = std::move(handler);
}

void FakeEthernetImpl::SetQueueTxHandler(QueueTxHandler handler) {
  std::scoped_lock lock(lock_);
  queue_tx_handler_ = std::move(handler);
}

void FakeEthernetImpl::SetSetParamHandler(SetParamHandler handler) {
  std::scoped_lock lock(lock_);
  set_param_handler_ = std::move(handler);
}

void FakeEthernetImpl::ClearHandlers() {
  std::scoped_lock lock(lock_);
  get_bti_handler_ = nullptr;
  start_handler_ = nullptr;
  queue_tx_handler_ = nullptr;
  set_param_handler_ = nullptr;
}

size_t FakeEthernetImpl::query_calls() const {
  std::scoped_lock lock(lock_);
  return query_calls_;
}

size_t FakeEthernetImpl::stop_calls() const {
  std::scoped_lock lock(lock_);
  return stop_calls_;
}

size_t FakeEthernetImpl::start_calls() const {
  std::scoped_lock lock(lock_);
  return start_calls_;
}

size_t FakeEthernetImpl::queue_tx_calls() const {
  std::scoped_lock lock(lock_);
  return queue_tx_calls_;
}

size_t FakeEthernetImpl::get_bti_calls() const {
  std::scoped_lock lock(lock_);
  return get_bti_calls_;
}

std::vector<SetParamCall> FakeEthernetImpl::TakeSetParamCalls() {
  std::scoped_lock lock(lock_);
  return std::exchange(set_param_calls_, {});
}

compat::DeviceServer::BanjoConfig FakeEthernetImpl::GetBanjoConfig() {
  compat::DeviceServer::BanjoConfig banjo_config;
  banjo_config.callbacks[ZX_PROTOCOL_ETHERNET_IMPL] = banjo_server_.callback();
  return banjo_config;
}

zx::result<> NetdeviceMigrationTestEnvironment::Serve(fdf::OutgoingDirectory& to_driver_vfs) {
  device_server_.Initialize(component::kDefaultInstance, {}, fake_ethernet_.GetBanjoConfig());
  if (zx_status_t status =
          device_server_.Serve(fdf::Dispatcher::GetCurrent()->async_dispatcher(), &to_driver_vfs);
      status != ZX_OK) {
    return zx::error(status);
  }
  return zx::ok();
}

void NetdeviceMigrationTest::TearDown() {
  fake_network_device_ifc_.ClearHandlers();
  RunWithFakeEthernet([](FakeEthernetImpl& fake_ethernet) { fake_ethernet.ClearHandlers(); });
  StopDriver();
  EXPECT_OK(fake_network_device_ifc_.DrainDispatcher(zx::deadline_after(kWaitTimeout)));
  fake_network_device_ifc_.Shutdown();
}

zx::result<> NetdeviceMigrationTest::StartDriver() {
  zx::result<> result = driver_test_.StartDriver();
  if (result.is_ok()) {
    driver_started_ = true;
  }
  return result;
}

void NetdeviceMigrationTest::StopDriver() {
  if (driver_started_) {
    ASSERT_OK(driver_test_.StopDriver().status_value());
    driver_started_ = false;
  }
}

void NetdeviceMigrationTest::AssertDriverIsRunning() {
  // Provide a method with the explicit verification that the driver is running. This should
  // hopefully prevent tests from accidentally using IsDriverRunning to test that the driver was
  // removed. Doing so is not safe since it's an asynchronous process that might not be completed
  // by the time the test performs the check.
  ASSERT_TRUE(IsDriverRunning());
}

void NetdeviceMigrationTest::WaitUntilDriverIsNotRunning() {
  for (size_t i = 0; i < 20'000; ++i) {
    if (!IsDriverRunning()) {
      return;
    }
    zx::nanosleep(zx::deadline_after(zx::msec(1)));
  }
  FAIL() << "Driver did not stop running within the timeout";
}

void NetdeviceMigrationTest::ConnectToNetDevice() {
  zx::result client = driver_test_.Connect<netdev::Service::NetworkDeviceImpl>();
  ASSERT_OK(client.status_value());
  netdevice_client_.Bind(std::move(client.value()));
  ASSERT_TRUE(netdevice_client_.is_valid());
}

void NetdeviceMigrationTest::SetUpWithFeatures(uint32_t features) {
  RunWithFakeEthernet([&](FakeEthernetImpl& fake_ethernet) {
    fake_ethernet.SetInfo({
        .features = features,
        .mtu = ETH_MTU_SIZE,
        .mac = {0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF},
        .netbuf_size = kNetbufSz,
    });
  });
  ASSERT_OK(StartDriver().status_value());
  RunWithFakeEthernet(
      [](FakeEthernetImpl& fake_ethernet) { EXPECT_EQ(fake_ethernet.query_calls(), 1u); });

  ASSERT_NO_FATAL_FAILURE(ConnectToNetDevice());

  fit::deferred_callback clear_add_port = ScopedNetworkDeviceHandler(
      &FakeNetworkDeviceIfc::SetAddPortHandler,
      [this](netdev::wire::NetworkDeviceIfcAddPortRequest* request, fdf::Arena& arena,
             FakeNetworkDeviceIfc::AddPortCompleter::Sync& completer) {
        EXPECT_EQ(request->id, netdevice_migration::NetdeviceMigration::kPortId);
        if (port_client_.is_valid() || !request->port.is_valid()) {
          ADD_FAILURE() << "Unexpected or invalid AddPort request";
          completer.buffer(arena).Reply(ZX_ERR_BAD_STATE);
          return;
        }
        port_client_.Bind(std::move(request->port));
        completer.buffer(arena).Reply(ZX_OK);
      });

  fdf::Arena arena(0u);
  fdf::WireUnownedResult result =
      netdevice_client_.buffer(arena)->Init(fake_network_device_ifc_.Serve());
  ASSERT_OK(result.status());
  ASSERT_OK(result->s);
  clear_add_port.call();
  ASSERT_EQ(fake_network_device_ifc_.add_port_calls(), 1u);
  ASSERT_TRUE(port_client_.is_valid());
}

void NetdeviceMigrationTest::StartEthernet() {
  ASSERT_TRUE(netdevice_client_.is_valid());
  ASSERT_NO_FATAL_FAILURE(NetdevImplPrepareVmo(kVmoId));
  ASSERT_NO_FATAL_FAILURE(NetdevImplStart(ZX_OK));
  // Call QueueRxSpace to start Ethernet, the start is deferred until QueueRxSpace is called the
  // first time. No need to pass any buffers.
  ASSERT_NO_FATAL_FAILURE(QueueRxSpace(nullptr, 0));
}

void NetdeviceMigrationTest::NetdevImplStart(zx_status_t expected) {
  fdf::Arena arena(0u);
  fdf::WireUnownedResult result = netdevice_client_.buffer(arena)->Start();

  ASSERT_OK(result.status());
  ASSERT_EQ(result->s, expected);
}

void NetdeviceMigrationTest::NetdevImplPrepareVmo(uint8_t vmo_id) {
  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(kVmoSize, 0, &vmo));
  NetdevImplPrepareVmo(vmo_id, std::move(vmo));
}

void NetdeviceMigrationTest::NetdevImplPrepareVmo(uint8_t vmo_id, zx::vmo vmo) {
  fdf::Arena arena(0u);
  fdf::WireUnownedResult result =
      netdevice_client_.buffer(arena)->PrepareVmo(vmo_id, std::move(vmo));
  ASSERT_OK(result.status());
  ASSERT_OK(result->s);
}

bool NetdeviceMigrationTest::CheckTxNetbuf(uint32_t options, const ethernet_netbuf_t* netbuf,
                                           const uint8_t* data_buffer, size_t data_size,
                                           bool expect_phys,
                                           ethernet_impl_queue_tx_callback callback) {
  EXPECT_EQ(options, 0u);
  if (netbuf == nullptr || callback == nullptr) {
    ADD_FAILURE() << "EthernetImplQueueTx called with null netbuf or callback";
    return false;
  }
  EXPECT_EQ(netbuf->data_buffer, data_buffer);
  EXPECT_EQ(netbuf->data_size, data_size);
  EXPECT_EQ(netbuf->flags, 0u);
  EXPECT_EQ(netbuf->reserved, 0);
  if (expect_phys) {
    EXPECT_NE(netbuf->phys, 0ul);
  } else {
    EXPECT_EQ(netbuf->phys, 0ul);
  }
  return true;
}

fit::deferred_callback NetdeviceMigrationTest::ExpectOnlinePortStatusChanged(
    libsync::Completion& completion) {
  return ScopedNetworkDeviceHandler(
      &FakeNetworkDeviceIfc::SetPortStatusChangedHandler,
      [&completion](netdev::wire::NetworkDeviceIfcPortStatusChangedRequest* request) {
        EXPECT_EQ(request->id, netdevice_migration::NetdeviceMigration::kPortId);
        EXPECT_TRUE(request->new_status.has_flags());
        if (request->new_status.has_flags()) {
          EXPECT_EQ(request->new_status.flags(),
                    fuchsia_hardware_network::wire::StatusFlags::kOnline);
        }
        EXPECT_TRUE(request->new_status.has_mtu());
        if (request->new_status.has_mtu()) {
          EXPECT_EQ(request->new_status.mtu(), ETH_MTU_SIZE);
        }
        EXPECT_FALSE(request->wake_lease.is_valid());
        completion.Signal();
      });
}

void NetdeviceMigrationTest::QueueTx(bool has_phys) {
  ASSERT_NO_FATAL_FAILURE(NetdevImplPrepareVmo(kVmoId));
  ASSERT_NO_FATAL_FAILURE(NetdevImplStart(ZX_OK));
  const uint8_t* vmo_start = nullptr;
  RunWithHelper([&](netdevice_migration::NetdeviceMigrationTestHelper& helper) {
    vmo_start = helper.WithVmoStore<uint8_t*>(
        [](netdevice_migration::NetdeviceMigrationVmoStore& vmo_store) {
          auto* vmo = vmo_store.GetVmo(kVmoId);
          return vmo->data().data();
        });
  });

  constexpr uint32_t kBufId = 42;
  netdev::wire::BufferRegion region = {.vmo = kVmoId, .length = ETH_MTU_SIZE};
  netdev::wire::TxBuffer buf = {
      .id = kBufId,
      .data = fidl::VectorView<netdev::wire::BufferRegion>::FromExternal(&region, 1),
  };
  fit::deferred_callback clear_handler = ScopedEthernetHandler(
      &FakeEthernetImpl::SetQueueTxHandler,
      [has_phys, vmo_start, length = region.length](uint32_t options, ethernet_netbuf_t* netbuf,
                                                    ethernet_impl_queue_tx_callback callback,
                                                    void* cookie) {
        if (!CheckTxNetbuf(options, netbuf, vmo_start, length, has_phys, callback)) {
          return;
        }
        callback(cookie, ZX_OK, netbuf);
      });
  libsync::Completion completed_tx;
  fit::deferred_callback clear_complete_tx =
      ScopedNetworkDeviceHandler(&FakeNetworkDeviceIfc::SetCompleteTxHandler,
                                 [&](netdev::wire::NetworkDeviceIfcCompleteTxRequest* request) {
                                   EXPECT_EQ(request->tx.size(), 1u);
                                   if (!request->tx.empty()) {
                                     EXPECT_EQ(request->tx[0].id, kBufId);
                                     EXPECT_EQ(request->tx[0].status, ZX_OK);
                                   }
                                   completed_tx.Signal();
                                 });
  fdf::Arena arena(0u);
  ASSERT_OK(netdevice_client_.buffer(arena)
                ->QueueTx(fidl::VectorView<netdev::wire::TxBuffer>::FromExternal(&buf, 1))
                .status());
  ASSERT_OK(completed_tx.Wait(zx::deadline_after(kWaitTimeout)));
  clear_complete_tx.call();
  clear_handler.call();
  EXPECT_EQ(FakeNetworkDevice().complete_tx_calls(), 1u);
  RunWithFakeEthernet(
      [](FakeEthernetImpl& fake_ethernet) { EXPECT_EQ(fake_ethernet.queue_tx_calls(), 1u); });
}

void NetdeviceMigrationTest::QueueRxSpace(netdev::wire::RxSpaceBuffer* buffers,
                                          size_t buffers_count,
                                          std::initializer_list<QueueRxBehavior> expectations) {
  auto has_expectation = [&](QueueRxBehavior expectation) {
    return std::ranges::find(expectations, expectation) != expectations.end();
  };

  libsync::Completion ethernet_impl_start_done;
  fit::deferred_callback clear_start_handler;
  if (!queued_rx_space_ && has_expectation(QueueRxBehavior::kExpectEthernetStart)) {
    // The call to Ethernet.Start is deferred to the first call to QueueRxSpace to ensure there
    // are receive buffers available as soon as Start is called. After the first call it is not
    // expected to be called again.
    clear_start_handler = ScopedEthernetHandler(
        &FakeEthernetImpl::SetStartHandler, [&](const ethernet_ifc_protocol_t* ifc) {
          ethernet_ifc_client_ = ddk::EthernetIfcProtocolClient(ifc);
          ethernet_impl_start_done.Signal();
          return ZX_OK;
        });
    queued_rx_space_ = true;
  }
  size_t rx_space_before = 0;
  if (has_expectation(QueueRxBehavior::kExpectQueueSuccess)) {
    RunWithHelper([&](netdevice_migration::NetdeviceMigrationTestHelper& helper) {
      rx_space_before =
          helper.WithRxSpaces<size_t>([](const auto& rx_spaces) { return rx_spaces.size(); });
    });
  }
  fdf::Arena arena(0u);
  ASSERT_OK(netdevice_client_.buffer(arena)
                ->QueueRxSpace(fidl::VectorView<netdev::wire::RxSpaceBuffer>::FromExternal(
                    buffers, buffers_count))
                .status());
  if (has_expectation(QueueRxBehavior::kExpectQueueSuccess)) {
    size_t rx_space = rx_space_before;
    for (size_t i = 0; i < 20'000; ++i) {
      RunWithHelper([&](netdevice_migration::NetdeviceMigrationTestHelper& helper) {
        rx_space =
            helper.WithRxSpaces<size_t>([](const auto& rx_spaces) { return rx_spaces.size(); });
      });
      if (rx_space == rx_space_before + buffers_count) {
        break;
      }
      zx::nanosleep(zx::deadline_after(zx::msec(1)));
    }
    ASSERT_EQ(rx_space, rx_space_before + buffers_count)
        << "Never reached expected amount of rx space";
  }
  if (clear_start_handler) {
    ASSERT_OK(ethernet_impl_start_done.Wait(zx::deadline_after(kWaitTimeout)));
    clear_start_handler.call();
    ASSERT_TRUE(ethernet_ifc_client_.is_valid());
    RunWithFakeEthernet(
        [](FakeEthernetImpl& fake_ethernet) { EXPECT_EQ(fake_ethernet.start_calls(), 1u); });
  }
}

void NetdeviceMigrationTest::RunWithDriver(
    fit::callback<void(netdevice_migration::NetdeviceMigration&)> callback) {
  driver_test_.RunInDriverContext(std::move(callback));
}

void NetdeviceMigrationTest::RunWithHelper(
    fit::callback<void(netdevice_migration::NetdeviceMigrationTestHelper&)> callback) {
  driver_test_.RunInDriverContext([&](netdevice_migration::NetdeviceMigration& driver) {
    netdevice_migration::NetdeviceMigrationTestHelper helper(driver);
    callback(helper);
  });
}

void NetdeviceMigrationTest::RunWithFakeEthernet(fit::callback<void(FakeEthernetImpl&)> callback) {
  driver_test_.RunInEnvironmentTypeContext(
      [&](NetdeviceMigrationTestEnvironment& env) { callback(env.FakeEthernet()); });
}

fdf::WireSyncClient<netdev::MacAddr> NetdeviceMigrationTest::CreateMacAddrClient() {
  fdf::Arena arena(0u);
  fdf::WireUnownedResult mac = PortClient().buffer(arena)->GetMac();
  ZX_ASSERT_MSG(mac.ok(), "Failed to get mac: %s", mac.FormatDescription().c_str());

  return fdf::WireSyncClient<netdev::MacAddr>(std::move(mac->mac_ifc));
}

std::multiset<SetParamCall> NetdeviceMigrationTest::TakeSetParamCalls() {
  std::vector<SetParamCall> calls;
  RunWithFakeEthernet(
      [&](FakeEthernetImpl& fake_ethernet) { calls = fake_ethernet.TakeSetParamCalls(); });
  return std::multiset<SetParamCall>(std::make_move_iterator(calls.begin()),
                                     std::make_move_iterator(calls.end()));
}

void NetdeviceMigrationTest::ExpectSetModeWithStatus(zx_status_t status) {
  fit::deferred_callback clear_handler =
      ScopedEthernetHandler(&FakeEthernetImpl::SetSetParamHandler,
                            [status](uint32_t, int32_t, const uint8_t*, size_t) { return status; });

  using fuchsia_hardware_network::wire::MacFilterMode;
  fdf::Arena arena(0u);
  fdf::WireSyncClient<netdev::MacAddr> mac_addr_client = CreateMacAddrClient();

  constexpr size_t kFilterCount = netdevice_migration::NetdeviceMigration::kMulticastFilterMax;
  fidl::VectorView<fuchsia_net::wire::MacAddress> mac_filter(arena, kFilterCount);
  std::vector<uint8_t> expected_macs;
  expected_macs.reserve(kFilterCount * ETH_MAC_SIZE);
  for (size_t i = 0; i < mac_filter.size(); ++i) {
    // Fill each MAC address with {i, i + 1, ...} for distinct test data.
    std::iota(std::begin(mac_filter[i].octets), std::end(mac_filter[i].octets), i);
    expected_macs.insert(expected_macs.end(), mac_filter[i].octets.begin(),
                         mac_filter[i].octets.end());
  }

  ASSERT_OK(
      mac_addr_client.buffer(arena)->SetMode(MacFilterMode::kMulticastFilter, mac_filter).status());
  EXPECT_EQ(TakeSetParamCalls(), (std::multiset<SetParamCall>{
                                     {
                                         .param = ETHERNET_SETPARAM_MULTICAST_PROMISC,
                                         .value = 0,
                                     },
                                     {
                                         .param = ETHERNET_SETPARAM_PROMISC,
                                         .value = 0,
                                     },
                                     {
                                         .param = ETHERNET_SETPARAM_MULTICAST_FILTER,
                                         .value = static_cast<int32_t>(kFilterCount),
                                         .data = expected_macs,
                                     },
                                 }));

  ASSERT_OK(
      mac_addr_client.buffer(arena)->SetMode(MacFilterMode::kMulticastPromiscuous, {}).status());
  EXPECT_EQ(TakeSetParamCalls(), (std::multiset<SetParamCall>{
                                     {
                                         .param = ETHERNET_SETPARAM_PROMISC,
                                         .value = 0,
                                     },
                                     {
                                         .param = ETHERNET_SETPARAM_MULTICAST_PROMISC,
                                         .value = 1,
                                     },
                                 }));

  ASSERT_OK(mac_addr_client.buffer(arena)->SetMode(MacFilterMode::kPromiscuous, {}).status());
  EXPECT_EQ(TakeSetParamCalls(), (std::multiset<SetParamCall>{
                                     {
                                         .param = ETHERNET_SETPARAM_PROMISC,
                                         .value = 1,
                                     },
                                 }));

  ASSERT_NO_FATAL_FAILURE(AssertDriverIsRunning());
}

bool NetdeviceMigrationTest::IsDriverRunning() {
  bool is_running = false;
  driver_test_.RunInNodeContext([&](fdf_testing::TestNode& node) { is_running = node.HasNode(); });
  return is_running;
}

void NetdeviceMigrationDefaultSetupTest::SetUp() {
  ASSERT_NO_FATAL_FAILURE(NetdeviceMigrationTest::SetUp());
  ASSERT_NO_FATAL_FAILURE(SetUpWithFeatures(0));
}

}  // namespace netdevice_migration_testing
