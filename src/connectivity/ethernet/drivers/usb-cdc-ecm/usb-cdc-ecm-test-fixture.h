// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_CONNECTIVITY_ETHERNET_DRIVERS_USB_CDC_ECM_USB_CDC_ECM_TEST_FIXTURE_H_
#define SRC_CONNECTIVITY_ETHERNET_DRIVERS_USB_CDC_ECM_USB_CDC_ECM_TEST_FIXTURE_H_

#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.request/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/test_base.h>
#include <fuchsia/hardware/ethernet/c/banjo.h>
#include <fuchsia/hardware/usb/composite/c/banjo.h>
#include <lib/async/dispatcher.h>
#include <lib/driver/compat/cpp/banjo_server.h>
#include <lib/driver/compat/cpp/device_server.h>
#include <lib/driver/outgoing/cpp/outgoing_directory.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/fit/function.h>
#include <lib/zx/result.h>
#include <lib/zx/vmo.h>
#include <zircon/compiler.h>
#include <zircon/errors.h>
#include <zircon/types.h>

#include <cstddef>
#include <cstdint>
#include <deque>
#include <functional>
#include <initializer_list>
#include <map>
#include <memory>
#include <mutex>
#include <optional>
#include <span>
#include <string>
#include <unordered_map>
#include <vector>

#include <fbl/mutex.h>
#include <gtest/gtest.h>

#include "src/connectivity/ethernet/drivers/usb-cdc-ecm/usb-cdc-ecm.h"

namespace usb_cdc_ecm_testing {

inline constexpr uint8_t kTestIntEpAddr = static_cast<uint8_t>(
    uint32_t{fidl::ToUnderlying(fuchsia_hardware_usb_descriptor::EndpointDirection::kIn)} | 0x01u);
inline constexpr uint8_t kTestRxEpAddr = static_cast<uint8_t>(
    uint32_t{fidl::ToUnderlying(fuchsia_hardware_usb_descriptor::EndpointDirection::kIn)} | 0x02u);
inline constexpr uint8_t kTestTxEpAddr = static_cast<uint8_t>(
    uint32_t{fidl::ToUnderlying(fuchsia_hardware_usb_descriptor::EndpointDirection::kOut)} | 0x03u);
inline constexpr uint16_t kTestMtu = 32768;
inline constexpr uint16_t kTestIntMaxPacketSize = 64;

std::vector<uint8_t> BuildDefaultMacStringDescriptor();
std::vector<uint8_t> BuildCommDescriptors(uint16_t mtu = kTestMtu,
                                          uint16_t int_max_packet_size = kTestIntMaxPacketSize);
std::vector<uint8_t> BuildDataDescriptors();
std::vector<uint8_t> BuildValidCdcEcmDescriptors(
    uint16_t mtu = kTestMtu, uint16_t int_max_packet_size = kTestIntMaxPacketSize);

template <typename T>
std::vector<uint8_t> ToBytes(const T& value) {
  const auto* ptr = reinterpret_cast<const uint8_t*>(&value);
  return std::vector<uint8_t>(ptr, ptr + sizeof(value));
}

struct CompletionSpec {
  zx_status_t status = ZX_OK;
  std::vector<uint8_t> data;
  std::optional<size_t> actual_override;

  static CompletionSpec Status(zx_status_t status, size_t actual = 0);
  static CompletionSpec Data(zx_status_t status, std::vector<uint8_t> data,
                             std::optional<size_t> actual_override = std::nullopt);
};

// FIDL Endpoint server fake with VMO tracking, batched completions, malformed completion
// injection, disconnect simulation, and zero-sleep wakeup notifications. Mutex-guarded counters,
// setters, and read helpers are thread-safe (clear the SetOnCancelAll hook on the environment
// dispatcher before freeing captures, since it runs outside mutex_); binding-touching operations
// (Connect, Disconnect, CompleteNext, CompleteBatch, SendRawCompletions, FIDL handlers, and
// destruction) must run on the bound environment dispatcher (e.g., inside
// RunInEnvironmentTypeContext).
class FakeCdcEndpoint : public fidl::Server<fuchsia_hardware_usb_endpoint::Endpoint> {
 public:
  FakeCdcEndpoint(uint8_t ep_addr, fit::function<void()> notify_wakeup);

  void Connect(async_dispatcher_t* dispatcher,
               fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> server);
  void Disconnect(zx_status_t epitaph = ZX_ERR_CANCELED);

  // fuchsia_hardware_usb_endpoint::Endpoint implementation.
  void GetInfo(GetInfoCompleter::Sync& completer) override;
  void GetAlignmentInfo(GetAlignmentInfoCompleter::Sync& completer) override;
  void RegisterVmos(RegisterVmosRequest& request, RegisterVmosCompleter::Sync& completer) override;
  void UnregisterVmos(UnregisterVmosRequest& request,
                      UnregisterVmosCompleter::Sync& completer) override;
  void QueueRequests(QueueRequestsRequest& request,
                     QueueRequestsCompleter::Sync& completer) override;
  void CancelAll(CancelAllCompleter::Sync& completer) override;

  uint8_t ep_addr() const { return ep_addr_; }

  size_t QueuedCount() const;
  size_t TotalQueuedCount() const;
  size_t CancelAllCount() const;
  size_t UnbindCount() const;
  size_t AutoCompleteCount() const;
  void ResetAutoCompleteCount();

  void SetAutoCompleteStatus(std::optional<zx_status_t> status);
  void SetRegisterVmoLimit(std::optional<size_t> limit);
  void SetCancelAllStatus(zx_status_t status);
  void SetOnCancelAll(std::function<void(FakeCdcEndpoint&)> cb);

  std::optional<bool> FrontShort() const;
  zx::result<std::vector<uint8_t>> ReadFrontData() const;
  zx::result<std::vector<std::vector<uint8_t>>> ReadAllQueuedData() const;

  bool CompleteNext(zx_status_t status, size_t actual = 0);
  bool CompleteNext(zx_status_t status, std::vector<uint8_t> data,
                    std::optional<size_t> actual_override = std::nullopt);
  bool CompleteBatch(const std::vector<CompletionSpec>& specs);
  bool SendRawCompletions(std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);

 private:
  struct RegisteredVmo {
    zx::vmo vmo;
    size_t size = 0;
  };

  zx::result<std::vector<uint8_t>> ReadRequestDataLocked(
      const fuchsia_hardware_usb_request::Request& req) const __TA_REQUIRES(mutex_);
  void OnUnbound(uint64_t gen);
  fuchsia_hardware_usb_endpoint::Completion BuildCompletionLocked(
      fuchsia_hardware_usb_request::Request req, const CompletionSpec& spec) __TA_REQUIRES(mutex_);
  static void SendCompletionsChunked(
      const fidl::ServerBinding<fuchsia_hardware_usb_endpoint::Endpoint>& binding,
      std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);

  const uint8_t ep_addr_;
  fit::function<void()> notify_wakeup_;

  mutable std::mutex mutex_;
  bool connected_ __TA_GUARDED(mutex_) = false;
  uint64_t binding_gen_ __TA_GUARDED(mutex_) = 0;
  size_t connect_count_ __TA_GUARDED(mutex_) = 0;
  size_t unbind_count_ __TA_GUARDED(mutex_) = 0;
  std::unordered_map<uint64_t, RegisteredVmo> vmos_ __TA_GUARDED(mutex_);
  std::deque<fuchsia_hardware_usb_request::Request> requests_ __TA_GUARDED(mutex_);
  size_t total_queued_count_ __TA_GUARDED(mutex_) = 0;
  size_t cancel_all_count_ __TA_GUARDED(mutex_) = 0;
  size_t auto_complete_count_ __TA_GUARDED(mutex_) = 0;
  std::optional<zx_status_t> auto_complete_status_ __TA_GUARDED(mutex_);
  std::optional<size_t> register_vmo_limit_ __TA_GUARDED(mutex_);
  zx_status_t cancel_all_status_ __TA_GUARDED(mutex_) = ZX_OK;
  std::function<void(FakeCdcEndpoint&)> on_cancel_all_ __TA_GUARDED(mutex_);
  // Declare ServerBinding last so its destructor synchronously tears down the binding on the
  // environment dispatcher (discarding the close handler) before FakeCdcEndpoint state is
  // destroyed.
  std::optional<fidl::ServerBinding<fuchsia_hardware_usb_endpoint::Endpoint>> binding_;
};

// FIDL Usb server fake. CreateHandler (and its returned handler), CloseBindings, FIDL handlers,
// and destruction must run on the bound environment dispatcher. Other methods are mutex-guarded
// and safe cross-thread; binding-touching ops on Endpoint()'s return value stay
// dispatcher-confined, and hooks run outside mutex_ so clear them on the environment dispatcher
// before freeing captures.
class FakeUsbFidlServer : public fidl::testing::TestBase<fuchsia_hardware_usb::Usb> {
 public:
  FakeUsbFidlServer();

  void SetDispatcher(async_dispatcher_t* dispatcher);
  fidl::ProtocolHandler<fuchsia_hardware_usb::Usb> CreateHandler(async_dispatcher_t* dispatcher);
  void CloseBindings();

  void SetWakeupDispatcher(async_dispatcher_t* dispatcher);
  void NotifyWakeup();

  FakeCdcEndpoint& Endpoint(uint8_t ep_addr);
  void SetConnectError(uint8_t ep_addr, zx_status_t status);
  std::vector<uint8_t> ConnectedEndpoints() const;
  size_t ResetEndpointCount(uint8_t ep_addr) const;

  uint16_t last_packet_filter() const;
  size_t control_out_count() const;
  size_t set_interface_count() const;

  void set_control_out_status(zx_status_t status);
  // Queues per-call ControlOut() statuses consumed in FIFO order; once empty,
  // ControlOut() falls back to control_out_status_.
  void set_control_out_statuses(std::initializer_list<zx_status_t> statuses);
  // When set, invoked outside mutex_ for each OUT ControlTransfer(); the hook must invoke the
  // provided finish callback to complete the FIDL reply.
  void set_on_control_out(std::function<void(uint8_t, uint16_t, fit::callback<void()>)> cb);
  void set_reset_endpoint_status(zx_status_t status);
  void set_on_reset_endpoint(std::function<void(uint8_t)> cb);
  void set_descriptors(std::vector<uint8_t> descriptors);
  void set_get_descriptors_status(zx_status_t status);
  void AppendDescriptors(std::span<const uint8_t> bytes);

  // fuchsia_hardware_usb::Usb implementation.
  void GetDescriptors(GetDescriptorsCompleter::Sync& completer) override;
  void ControlTransfer(ControlTransferRequest& request,
                       ControlTransferCompleter::Sync& completer) override;
  void SetInterface(SetInterfaceRequest& request, SetInterfaceCompleter::Sync& completer) override;
  void ResetEndpoint(ResetEndpointRequest& request,
                     ResetEndpointCompleter::Sync& completer) override;
  void ConnectToEndpoint(ConnectToEndpointRequest& request,
                         ConnectToEndpointCompleter::Sync& completer) override;
  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override;
  void handle_unknown_method(fidl::UnknownMethodMetadata<fuchsia_hardware_usb::Usb> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer) override;

 private:
  FakeCdcEndpoint& EndpointLocked(uint8_t ep_addr) __TA_REQUIRES(mutex_);

  mutable std::mutex mutex_;
  async_dispatcher_t* dispatcher_ __TA_GUARDED(mutex_) = nullptr;
  std::vector<uint8_t> descriptors_ __TA_GUARDED(mutex_);
  zx_status_t get_descriptors_status_ __TA_GUARDED(mutex_) = ZX_OK;
  std::map<uint8_t, std::unique_ptr<FakeCdcEndpoint>> endpoints_ __TA_GUARDED(mutex_);
  std::map<uint8_t, zx_status_t> connect_errors_ __TA_GUARDED(mutex_);
  std::vector<uint8_t> connected_endpoints_ __TA_GUARDED(mutex_);
  size_t int_reset_count_ __TA_GUARDED(mutex_) = 0;
  size_t rx_reset_count_ __TA_GUARDED(mutex_) = 0;
  size_t tx_reset_count_ __TA_GUARDED(mutex_) = 0;
  uint16_t last_packet_filter_ __TA_GUARDED(mutex_) = 0;
  size_t control_out_count_ __TA_GUARDED(mutex_) = 0;
  size_t set_interface_count_ __TA_GUARDED(mutex_) = 0;
  zx_status_t control_out_status_ __TA_GUARDED(mutex_) = ZX_OK;
  std::deque<zx_status_t> control_out_statuses_ __TA_GUARDED(mutex_);
  zx_status_t reset_endpoint_status_ __TA_GUARDED(mutex_) = ZX_OK;
  std::function<void(uint8_t)> on_reset_endpoint_ __TA_GUARDED(mutex_);
  std::function<void(uint8_t, uint16_t, fit::callback<void()>)> on_control_out_
      __TA_GUARDED(mutex_);

  std::mutex wakeup_mutex_;
  async_dispatcher_t* wakeup_dispatcher_ __TA_GUARDED(wakeup_mutex_) = nullptr;

  fidl::ServerBindingGroup<fuchsia_hardware_usb::Usb> bindings_;
};

// Banjo USB composite parent fake for claiming additional interfaces when no IAD is present.
class FakeUsbCompositeServer {
 public:
  explicit FakeUsbCompositeServer(fit::function<void(std::span<const uint8_t>)> on_claim_interface);

  compat::DeviceServer::BanjoConfig GetBanjoConfig();
  size_t claimed_interface_count() const;
  void set_additional_descriptors(std::vector<uint8_t> additional_descriptors);

 private:
  static size_t CompositeGetAdditionalDescriptorLength(void* ctx);
  static zx_status_t CompositeGetAdditionalDescriptorList(void* ctx, uint8_t* out_descs_buffer,
                                                          size_t descs_size,
                                                          size_t* out_descs_actual);
  static zx_status_t CompositeClaimInterface(void* ctx, const usb_interface_descriptor_t* desc,
                                             uint32_t length);

  mutable fbl::Mutex mutex_;
  fit::function<void(std::span<const uint8_t>)> on_claim_interface_;
  std::vector<uint8_t> additional_descriptors_ __TA_GUARDED(mutex_);
  size_t claimed_interface_count_ __TA_GUARDED(mutex_) = 0;
  usb_composite_protocol_ops_t composite_ops_{};
  compat::BanjoServer composite_banjo_server_;
};

class UsbCdcEcmTestEnvironment : public fdf_testing::Environment {
 public:
  UsbCdcEcmTestEnvironment();

  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override;

  FakeUsbCompositeServer& composite_server() { return composite_server_; }
  FakeUsbFidlServer& usb_fidl_server() { return usb_fidl_server_; }

 private:
  // Declare usb_fidl_server_ before composite_server_ and device_server_ last so device_server_
  // tears down first and composite_server_'s claim callback never dangles.
  FakeUsbFidlServer usb_fidl_server_;
  FakeUsbCompositeServer composite_server_;
  compat::DeviceServer device_server_;
};

class UsbCdcEcmFixtureConfig final {
 public:
  using DriverType = usb_cdc_ecm::UsbCdcEcm;
  using EnvironmentType = UsbCdcEcmTestEnvironment;
};

using DriverTest = fdf_testing::ForegroundDriverTest<UsbCdcEcmFixtureConfig>;

// Event-driven wait on the foreground dispatcher until |condition| is satisfied, with zero polling
// timers, sleeps, or arbitrary timeouts. State changes on the background fake USB FIDL server post
// a no-op wakeup task onto the foreground dispatcher so RunUntil(..., infinite()) re-evaluates
// |condition| immediately without lost wakeups.
void RunUntilEvent(DriverTest& driver_test, fit::function<bool()> condition);

// Drains all pending foreground events and runs a synchronization barrier through the background
// environment dispatcher.
void FlushDriverAndEnv(DriverTest& driver_test);

size_t GetQueuedCount(DriverTest& driver_test, uint8_t ep_addr);
size_t GetTotalQueuedCount(DriverTest& driver_test, uint8_t ep_addr);
size_t GetUnbindCount(DriverTest& driver_test, uint8_t ep_addr);
size_t GetResetEndpointCount(DriverTest& driver_test, uint8_t ep_addr);

// Callers must wrap in ASSERT_NO_FATAL_FAILURE.
void SendNetworkConnectionNotification(DriverTest& driver_test, bool online);

struct RecordedEthernetIfcState {
  std::vector<uint32_t> status_history;
  std::vector<std::vector<uint8_t>> received_frames;
};

ethernet_ifc_protocol_t StatusHistoryEthernetIfc(std::vector<uint32_t>* status_history);
ethernet_ifc_protocol_t NoOpEthernetIfc();
ethernet_ifc_protocol_t RecordingEthernetIfc(RecordedEthernetIfcState* state);

struct TestTxFrame {
  std::vector<uint8_t> storage;
  std::optional<zx_status_t> status;
};

// Callers must wrap in ASSERT_NO_FATAL_FAILURE.
void StartNoOpEthernet(usb_cdc_ecm::UsbCdcEcm* drv, ethernet_info_t* info_out);

// Queues a test TX frame using |cb| (defaults to storing the completion status in
// |frame->status| when |cb| is nullptr, in which case |cookie| must also be nullptr)
// and |cookie| (defaults to &frame->status).
void QueueTestTxFrame(usb_cdc_ecm::UsbCdcEcm* drv, size_t netbuf_size, TestTxFrame* frame,
                      const uint8_t* data, size_t len, ethernet_impl_queue_tx_callback cb = nullptr,
                      void* cookie = nullptr);

class UsbCdcEcmDriverTest : public ::testing::Test {
 public:
  DriverTest& driver_test() { return driver_test_; }

  size_t QueuedCount(uint8_t ep_addr);
  size_t TotalQueuedCount(uint8_t ep_addr);
  size_t CancelAllCount(uint8_t ep_addr);
  size_t AutoCompleteCount(uint8_t ep_addr);
  size_t ResetEndpointCount(uint8_t ep_addr);
  uint16_t LastPacketFilter();

  void SetControlOutStatus(zx_status_t status);
  void SetControlOutStatuses(std::initializer_list<zx_status_t> statuses);
  void SetOnControlOut(std::function<void(uint8_t, uint16_t, fit::callback<void()>)> cb);
  void SetResetEndpointStatus(zx_status_t status);
  void SetAutoCompleteStatus(uint8_t ep_addr, std::optional<zx_status_t> status);
  void ResetAutoCompleteCount(uint8_t ep_addr);

  bool CompleteNext(uint8_t ep_addr, zx_status_t status, size_t actual = 0);
  bool CompleteNext(uint8_t ep_addr, zx_status_t status, std::vector<uint8_t> data,
                    std::optional<size_t> actual_override = std::nullopt);
  bool CompleteBatch(uint8_t ep_addr, const std::vector<CompletionSpec>& specs);
  bool SendRawCompletions(uint8_t ep_addr,
                          std::vector<fuchsia_hardware_usb_endpoint::Completion> completions);
  zx::result<std::vector<uint8_t>> ReadFrontData(uint8_t ep_addr);

  // Callers must wrap in ASSERT_NO_FATAL_FAILURE.
  void SendNetworkConnection(bool online);

 protected:
  void SetUp() override;
  void TearDown() override;
  // Use instead of driver_test().StopDriver() so TearDown() does not double-stop.
  zx::result<> StopDriver() {
    driver_started_ = false;
    return driver_test_.StopDriver();
  }

 private:
  bool driver_started_ = false;
  DriverTest driver_test_;
};

}  // namespace usb_cdc_ecm_testing

#endif  // SRC_CONNECTIVITY_ETHERNET_DRIVERS_USB_CDC_ECM_USB_CDC_ECM_TEST_FIXTURE_H_
