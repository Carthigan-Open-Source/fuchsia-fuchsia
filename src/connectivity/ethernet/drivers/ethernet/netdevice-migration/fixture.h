// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_CONNECTIVITY_ETHERNET_DRIVERS_ETHERNET_NETDEVICE_MIGRATION_FIXTURE_H_
#define SRC_CONNECTIVITY_ETHERNET_DRIVERS_ETHERNET_NETDEVICE_MIGRATION_FIXTURE_H_

#include <fidl/fuchsia.hardware.network.driver/cpp/driver/fidl.h>
#include <fidl/fuchsia.hardware.network/cpp/fidl.h>
#include <fuchsia/hardware/ethernet/cpp/banjo.h>
#include <lib/driver/compat/cpp/banjo_server.h>
#include <lib/driver/compat/cpp/device_server.h>
#include <lib/driver/outgoing/cpp/outgoing_directory.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/fdf/cpp/arena.h>
#include <lib/fdf/cpp/dispatcher.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
#include <lib/sync/cpp/completion.h>
#include <lib/zx/bti.h>
#include <lib/zx/result.h>
#include <lib/zx/time.h>
#include <lib/zx/vmo.h>
#include <zircon/compiler.h>
#include <zircon/types.h>

#include <array>
#include <compare>
#include <cstddef>
#include <cstdint>
#include <initializer_list>
#include <mutex>
#include <optional>
#include <ostream>
#include <queue>
#include <set>
#include <type_traits>
#include <utility>
#include <vector>

#include <fbl/auto_lock.h>
#include <gtest/gtest.h>

#include "src/connectivity/ethernet/drivers/ethernet/netdevice-migration/netdevice_migration.h"

namespace netdevice_migration {

class NetdeviceMigrationTestHelper {
 public:
  explicit NetdeviceMigrationTestHelper(NetdeviceMigration& netdev) : netdev_(netdev) {}
  // Returns true iff the driver is ready to send frames.
  bool IsTxStarted() __TA_EXCLUDES(netdev_.tx_lock_) {
    std::scoped_lock tx_lock(netdev_.tx_lock_);
    return netdev_.tx_started_;
  }
  // Returns true iff the driver is ready to receive frames.
  bool IsRxStarted() __TA_EXCLUDES(netdev_.rx_lock_) {
    std::scoped_lock rx_lock(netdev_.rx_lock_);
    return netdev_.rx_started_;
  }
  size_t netbuf_size() const { return netdev_.netbuf_size_; }
  const netdev::DeviceImplInfo& Info() { return netdev_.info_; }
  const fuchsia_hardware_network::PortBaseInfo& PortInfo() { return netdev_.port_info_; }
  const std::array<uint8_t, ETH_MAC_SIZE>& Mac() { return netdev_.mac_; }
  const zx::bti& Bti() { return netdev_.eth_bti_; }
  template <typename T, typename F>
  T WithRxSpaces(F fn) __TA_EXCLUDES(netdev_.rx_lock_) {
    std::scoped_lock rx_lock(netdev_.rx_lock_);
    std::queue<netdev::wire::RxSpaceBuffer>& rx_spaces = netdev_.rx_spaces_;
    return fn(rx_spaces);
  }
  template <typename T, typename F>
  T WithVmoStore(F fn) __TA_EXCLUDES(netdev_.vmo_lock_) {
    fbl::AutoLock lock(&netdev_.vmo_lock_);
    NetdeviceMigrationVmoStore& vmo_store = *netdev_.vmo_store_;
    return fn(vmo_store);
  }
  template <typename T, typename F>
  T WithNetbufPool(F fn) __TA_EXCLUDES(netdev_.tx_lock_) {
    std::scoped_lock lock(netdev_.tx_lock_);
    NetbufPool& netbuf_pool = netdev_.netbuf_pool_;
    return fn(netbuf_pool);
  }

 private:
  NetdeviceMigration& netdev_;
};

}  // namespace netdevice_migration

namespace netdevice_migration_testing {

namespace netdev = fuchsia_hardware_network_driver;

inline constexpr size_t kMaxBufferSize = netdevice_migration::NetdeviceMigration::kMaxBufferSize;
inline constexpr size_t kVmoSize = 2 * kMaxBufferSize;
inline constexpr uint8_t kVmoId = 13;
inline constexpr uint32_t kFifoDepth = netdevice_migration::NetdeviceMigration::kFifoDepth;
// Include arbitrary bytes to exercise fuchsia.hardware.ethernet API contract.
inline constexpr size_t kNetbufSz = sizeof(ethernet_netbuf_t) + 40;

class FakeNetworkDeviceIfc : public fdf::WireServer<netdev::NetworkDeviceIfc> {
 public:
  using AddPortHandler = fit::function<void(netdev::wire::NetworkDeviceIfcAddPortRequest*,
                                            fdf::Arena&, AddPortCompleter::Sync&)>;
  using PortStatusChangedHandler =
      fit::function<void(netdev::wire::NetworkDeviceIfcPortStatusChangedRequest*)>;
  using CompleteRxHandler = fit::function<void(netdev::wire::NetworkDeviceIfcCompleteRxRequest*)>;
  using CompleteTxHandler = fit::function<void(netdev::wire::NetworkDeviceIfcCompleteTxRequest*)>;

  ~FakeNetworkDeviceIfc() override;

  fdf::ClientEnd<netdev::NetworkDeviceIfc> Serve();
  void Shutdown();

  // Flushes already-queued tasks and at most one already-armed channel dispatch
  // on the fake's dispatcher (and confirms any prior handler re-armed its wait).
  [[nodiscard]] zx_status_t SyncDispatcher(zx::time deadline);

  // Drains queued tasks and pending channel dispatches on the fake's dispatcher
  // after the peer has stopped sending.
  [[nodiscard]] zx_status_t DrainDispatcher(zx::time deadline);

  void PortStatusChanged(netdev::wire::NetworkDeviceIfcPortStatusChangedRequest* request,
                         fdf::Arena& arena, PortStatusChangedCompleter::Sync& completer) override;
  void AddPort(netdev::wire::NetworkDeviceIfcAddPortRequest* request, fdf::Arena& arena,
               AddPortCompleter::Sync& completer) override;
  void RemovePort(netdev::wire::NetworkDeviceIfcRemovePortRequest* request, fdf::Arena& arena,
                  RemovePortCompleter::Sync& completer) override;
  void CompleteRx(netdev::wire::NetworkDeviceIfcCompleteRxRequest* request, fdf::Arena& arena,
                  CompleteRxCompleter::Sync& completer) override;
  void CompleteTx(netdev::wire::NetworkDeviceIfcCompleteTxRequest* request, fdf::Arena& arena,
                  CompleteTxCompleter::Sync& completer) override;
  void DelegateRxLease(netdev::wire::NetworkDeviceIfcDelegateRxLeaseRequest* request,
                       fdf::Arena& arena, DelegateRxLeaseCompleter::Sync& completer) override;
  void UpdateRxBufferParams(netdev::wire::NetworkDeviceIfcUpdateRxBufferParamsRequest* request,
                            fdf::Arena& arena,
                            UpdateRxBufferParamsCompleter::Sync& completer) override;
  void RequestRxSpace(netdev::wire::NetworkDeviceIfcRequestRxSpaceRequest* request,
                      fdf::Arena& arena, RequestRxSpaceCompleter::Sync& completer) override;
  void AttachInterfaceManagementConnector(
      netdev::wire::NetworkDeviceIfcAttachInterfaceManagementConnectorRequest* request,
      fdf::Arena& arena, AttachInterfaceManagementConnectorCompleter::Sync& completer) override;

  void SetAddPortHandler(AddPortHandler handler);
  void SetPortStatusChangedHandler(PortStatusChangedHandler handler);
  void SetCompleteRxHandler(CompleteRxHandler handler);
  void SetCompleteTxHandler(CompleteTxHandler handler);
  void ClearHandlers();

  size_t total_calls() const;
  size_t add_port_calls() const;
  size_t port_status_changed_calls() const;
  size_t complete_rx_calls() const;
  size_t complete_tx_calls() const;

 private:
  fdf::UnownedSynchronizedDispatcher dispatcher_;
  // Held across handler invocations so Set*Handler(nullptr) and ClearHandlers()
  // synchronize with in-flight calls; handlers must not re-enter this fake.
  mutable std::mutex lock_;
  size_t total_calls_ __TA_GUARDED(lock_) = 0;
  size_t add_port_calls_ __TA_GUARDED(lock_) = 0;
  size_t port_status_changed_calls_ __TA_GUARDED(lock_) = 0;
  size_t complete_rx_calls_ __TA_GUARDED(lock_) = 0;
  size_t complete_tx_calls_ __TA_GUARDED(lock_) = 0;
  AddPortHandler add_port_handler_ __TA_GUARDED(lock_);
  PortStatusChangedHandler port_status_changed_handler_ __TA_GUARDED(lock_);
  CompleteRxHandler complete_rx_handler_ __TA_GUARDED(lock_);
  CompleteTxHandler complete_tx_handler_ __TA_GUARDED(lock_);
};

struct SetParamCall {
  uint32_t param = 0;
  int32_t value = 0;
  std::optional<std::vector<uint8_t>> data;

  auto operator<=>(const SetParamCall&) const = default;
};

void PrintTo(const SetParamCall& call, std::ostream* os);

class FakeEthernetImpl : public ddk::EthernetImplProtocol<FakeEthernetImpl> {
 public:
  using GetBtiHandler = fit::function<void(zx::bti*)>;
  using StartHandler = fit::function<zx_status_t(const ethernet_ifc_protocol_t*)>;
  using QueueTxHandler =
      fit::function<void(uint32_t, ethernet_netbuf_t*, ethernet_impl_queue_tx_callback, void*)>;
  using SetParamHandler = fit::function<zx_status_t(uint32_t, int32_t, const uint8_t*, size_t)>;

  zx_status_t EthernetImplQuery(uint32_t options, ethernet_info_t* out_info);
  void EthernetImplStop();
  zx_status_t EthernetImplStart(const ethernet_ifc_protocol_t* ifc);
  void EthernetImplQueueTx(uint32_t options, ethernet_netbuf_t* netbuf,
                           ethernet_impl_queue_tx_callback callback, void* cookie);
  zx_status_t EthernetImplSetParam(uint32_t param, int32_t value, const uint8_t* data_buffer,
                                   size_t data_size);
  void EthernetImplGetBti(zx::bti* out_bti);

  void SetInfo(ethernet_info_t info);
  void SetGetBtiHandler(GetBtiHandler handler);
  void SetStartHandler(StartHandler handler);
  void SetQueueTxHandler(QueueTxHandler handler);
  void SetSetParamHandler(SetParamHandler handler);
  void ClearHandlers();

  size_t query_calls() const;
  size_t stop_calls() const;
  size_t start_calls() const;
  size_t queue_tx_calls() const;
  size_t get_bti_calls() const;

  std::vector<SetParamCall> TakeSetParamCalls();
  compat::DeviceServer::BanjoConfig GetBanjoConfig();

 private:
  // Held across handler and QueueTx callback invocations so
  // Set*Handler(nullptr) and ClearHandlers() synchronize with in-flight calls;
  // handlers must not re-enter this fake (calling Set*Handler(), *_calls(), or
  // TakeSetParamCalls()).
  mutable std::mutex lock_;
  std::optional<ethernet_info_t> info_ __TA_GUARDED(lock_);
  size_t query_calls_ __TA_GUARDED(lock_) = 0;
  size_t stop_calls_ __TA_GUARDED(lock_) = 0;
  size_t start_calls_ __TA_GUARDED(lock_) = 0;
  size_t queue_tx_calls_ __TA_GUARDED(lock_) = 0;
  size_t get_bti_calls_ __TA_GUARDED(lock_) = 0;
  GetBtiHandler get_bti_handler_ __TA_GUARDED(lock_);
  StartHandler start_handler_ __TA_GUARDED(lock_);
  QueueTxHandler queue_tx_handler_ __TA_GUARDED(lock_);
  SetParamHandler set_param_handler_ __TA_GUARDED(lock_);
  std::vector<SetParamCall> set_param_calls_ __TA_GUARDED(lock_);

  compat::BanjoServer banjo_server_{ZX_PROTOCOL_ETHERNET_IMPL, this, &ethernet_impl_protocol_ops_};
};

class NetdeviceMigrationTestEnvironment : public fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override;

  FakeEthernetImpl& FakeEthernet() { return fake_ethernet_; }

 private:
  compat::DeviceServer device_server_;
  FakeEthernetImpl fake_ethernet_;
};

class TestConfig final {
 public:
  using DriverType = netdevice_migration::NetdeviceMigration;
  using EnvironmentType = NetdeviceMigrationTestEnvironment;
};

class NetdeviceMigrationTest : public ::testing::Test {
 protected:
  static constexpr zx::duration kWaitTimeout = zx::sec(30);

  void TearDown() override;

  zx::result<> StartDriver();
  void StopDriver();
  void AssertDriverIsRunning();
  void WaitUntilDriverIsNotRunning();
  void ConnectToNetDevice();
  void SetUpWithFeatures(uint32_t features);

  // Perform all the steps necessary to trigger a call to EthernetImpl::Start
  void StartEthernet();
  void NetdevImplStart(zx_status_t expected);
  void NetdevImplPrepareVmo(uint8_t vmo_id);
  void NetdevImplPrepareVmo(uint8_t vmo_id, zx::vmo vmo);

  static bool CheckTxNetbuf(uint32_t options, const ethernet_netbuf_t* netbuf,
                            const uint8_t* data_buffer, size_t data_size, bool expect_phys,
                            ethernet_impl_queue_tx_callback callback);

  template <typename Handler>
  [[nodiscard]] fit::deferred_callback ScopedNetworkDeviceHandler(
      void (FakeNetworkDeviceIfc::*setter)(Handler), std::type_identity_t<Handler> handler) {
    (fake_network_device_ifc_.*setter)(std::move(handler));
    return fit::defer_callback([this, setter] { (fake_network_device_ifc_.*setter)(nullptr); });
  }

  template <typename Handler>
  [[nodiscard]] fit::deferred_callback ScopedEthernetHandler(
      void (FakeEthernetImpl::*setter)(Handler), std::type_identity_t<Handler> handler) {
    RunWithFakeEthernet(
        [&](FakeEthernetImpl& fake_ethernet) { (fake_ethernet.*setter)(std::move(handler)); });
    return fit::defer_callback([this, setter] {
      RunWithFakeEthernet(
          [setter](FakeEthernetImpl& fake_ethernet) { (fake_ethernet.*setter)(nullptr); });
    });
  }

  [[nodiscard]] fit::deferred_callback ExpectOnlinePortStatusChanged(
      libsync::Completion& completion);

  // Use a helper method rather than a parameterized test so that we can leverage test fixtures for
  // alternate SetUp() implementations (parameterized tests can only use one test fixture).
  void QueueTx(bool has_phys);

  enum class QueueRxBehavior : uint8_t {
    kExpectEthernetStart,
    kExpectQueueSuccess,
  };

  // Helper method that will queue rx space buffers and set some expectations if requested. This
  // includes the deferred call to Ethernet start and taking the ifc out of that call to create the
  // ethernet_ifc client. It also waits until the expected number of RX spaces actually was queued
  // up in the driver. This is useful to ensure a synchronous flow of events. Note that this does
  // not work reliably when |buffers_count| is zero as there can be no measured difference after
  // the operation.
  void QueueRxSpace(netdev::wire::RxSpaceBuffer* buffers, size_t buffers_count,
                    std::initializer_list<QueueRxBehavior> expectations = {
                        QueueRxBehavior::kExpectEthernetStart,
                        QueueRxBehavior::kExpectQueueSuccess,
                    });

  void RunWithDriver(fit::callback<void(netdevice_migration::NetdeviceMigration&)> callback);
  void RunWithHelper(
      fit::callback<void(netdevice_migration::NetdeviceMigrationTestHelper&)> callback);
  void RunWithFakeEthernet(fit::callback<void(FakeEthernetImpl&)> callback);

  fdf::WireSyncClient<netdev::NetworkDeviceImpl>& NetDeviceClient() { return netdevice_client_; }
  fdf::WireSyncClient<netdev::NetworkPort>& PortClient() { return port_client_; }
  ddk::EthernetIfcProtocolClient& EthernetIfcClient() { return ethernet_ifc_client_; }

  fdf::WireSyncClient<netdev::MacAddr> CreateMacAddrClient();

  std::multiset<SetParamCall> TakeSetParamCalls();

  // Exercises SetMode across all three supported filtering modes when
  // EthernetImplSetParam returns `status`, asserting the expected Banjo calls
  // and that the driver stays running.
  void ExpectSetModeWithStatus(zx_status_t status);

  FakeNetworkDeviceIfc& FakeNetworkDevice() { return fake_network_device_ifc_; }

 private:
  bool IsDriverRunning();

  fdf_testing::BackgroundDriverTest<TestConfig> driver_test_;

  FakeNetworkDeviceIfc fake_network_device_ifc_;
  fdf::WireSyncClient<netdev::NetworkDeviceImpl> netdevice_client_;
  fdf::WireSyncClient<netdev::NetworkPort> port_client_;
  ddk::EthernetIfcProtocolClient ethernet_ifc_client_;
  bool driver_started_ = false;
  bool queued_rx_space_ = false;
};

class NetdeviceMigrationDefaultSetupTest : public NetdeviceMigrationTest {
 protected:
  void SetUp() override;
};

}  // namespace netdevice_migration_testing

#endif  // SRC_CONNECTIVITY_ETHERNET_DRIVERS_ETHERNET_NETDEVICE_MIGRATION_FIXTURE_H_
