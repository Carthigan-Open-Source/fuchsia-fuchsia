// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "adb-function.h"

#include <fidl/fuchsia.hardware.adb/cpp/fidl.h>
#include <lib/async-loop/default.h>
#include <lib/async/default.h>
#include <lib/driver/outgoing/cpp/outgoing_directory.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/fidl/cpp/wire/status.h>
#include <lib/fit/defer.h>
#include <lib/inspect/testing/cpp/inspect.h>
#include <lib/sync/completion.h>
#include <lib/zx/result.h>
#include <zircon/compiler.h>

#include <cstring>
#include <set>
#include <vector>

#include <gtest/gtest.h>
#include <usb-inspect/usb-inspect-test-helper.h>
#include <usb/usb-request.h>

#include "src/devices/usb/lib/usb-endpoint/testing/fake-usb-endpoint-server.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace usb_adb_function {

class UsbAdbTestHelper {
 public:
  static State state(const UsbAdbDevice& device) { return device.state_; }
  static void set_state(UsbAdbDevice& device, State state) { device.state_ = state; }
  static bool has_usb_function_binding(const UsbAdbDevice& device) {
    return device.usb_function_binding_.has_value();
  }
  static bool has_adb_binding(const UsbAdbDevice& device) {
    return device.adb_binding_.has_value();
  }
  static bool has_pending_start_adb(const UsbAdbDevice& device) {
    return device.pending_start_adb_.has_value();
  }
  static async_dispatcher_t* dispatcher(UsbAdbDevice& device) { return device.dispatcher(); }
  static bool CancelAllCompleted(const UsbAdbDevice& device) { return device.CancelAllCompleted(); }
  static bool DisableEndpointsCompleted(const UsbAdbDevice& device) {
    return device.DisableEndpointsCompleted();
  }
  static uint32_t PendingDisableEndpoints(const UsbAdbDevice& device) {
    return device.pending_disable_endpoints_;
  }
  static bool AllRequestsReturned(UsbAdbDevice& device) { return device.AllRequestsReturned(); }
  static bool InternalPoolsFull(UsbAdbDevice& device) {
    return device.bulk_out_ep_.RequestsFull() && device.bulk_in_ep_.RequestsFull();
  }
  static size_t BulkInEpPendingRequests(UsbAdbDevice& device) {
    return device.bulk_in_ep_.GetInFlightCount();
  }
  static size_t BulkOutEpPendingRequests(UsbAdbDevice& device) {
    return device.bulk_out_ep_.GetInFlightCount();
  }
  static size_t BulkTxVmoSize(const UsbAdbDevice& device) { return device.bulk_tx_vmo_size_; }
  static size_t TxPendingReqsCount(const UsbAdbDevice& device) {
    return device.tx_pending_reqs_.size();
  }
  static size_t BackTxPendingStart(const UsbAdbDevice& device) {
    return device.tx_pending_reqs_.empty() ? 0 : device.tx_pending_reqs_.back().start;
  }
  static size_t RxRequestsCount(const UsbAdbDevice& device) { return device.rx_requests_.size(); }
  static size_t PendingRepliesCount(const UsbAdbDevice& device) {
    return device.pending_replies_.size();
  }
  static inspect::Inspector GetInspector(UsbAdbDevice& device) {
    if (device.component_inspector_.has_value()) {
      return device.component_inspector_->inspector();
    }
    return {};
  }

  static usb_inspect::ThroughputTracker* GetThroughputTracker(UsbAdbDevice& device) {
    if (device.throughput_tracker_.has_value()) {
      return &*device.throughput_tracker_;
    }
    return nullptr;
  }
};

static constexpr uint32_t kBulkOutEp = 1;
static constexpr uint32_t kBulkInEp = 2;

class DelayedCancelEndpoint : public fake_usb_endpoint::FakeEndpoint {
 public:
  void GetInfo(GetInfoCompleter::Sync& completer) override {
    bool use_base = false;
    bool supports_sg = false;
    {
      std::lock_guard<std::mutex> _(lock_);
      use_base = !expected_get_info_.empty();
      supports_sg = supports_scatter_gather_;
    }
    if (use_base) {
      FakeEndpoint::GetInfo(completer);
      return;
    }
    if (!supports_sg) {
      completer.Reply(fit::as_error(ZX_ERR_NOT_SUPPORTED));
      return;
    }
    completer.Reply(fit::ok(fuchsia_hardware_usb_endpoint::EndpointInfo::WithBulk(
        fuchsia_hardware_usb_endpoint::BulkEndpointInfo().supports_scatter_gather(true))));
  }

  void set_supports_scatter_gather(bool supports_sg) {
    std::lock_guard<std::mutex> _(lock_);
    supports_scatter_gather_ = supports_sg;
  }

  void CancelAll(CancelAllCompleter::Sync& completer) override {
    zx_status_t reply_status = ZX_OK;
    {
      std::lock_guard<std::mutex> _(lock_);
      reply_status = cancel_status_;
      if (reply_status == ZX_OK && hold_cancel_) {
        delayed_cancels_.push_back(completer.ToAsync());
        return;
      }
    }
    // Requests are drained even when replying an error. This mirrors
    // Dwc3::EpServer::CancelAll(), which completes all active requests when the
    // controller is stopped or powered off. Replying an error without draining
    // would leave requests permanently outstanding and stall teardown.
    DoCancelAll(completer.ToAsync(), reply_status);
  }

  void ReleaseCancelAll() {
    std::vector<CancelAllCompleter::Async> completers;
    {
      std::lock_guard<std::mutex> _(lock_);
      completers = std::move(delayed_cancels_);
      delayed_cancels_.clear();
    }
    for (auto& completer : completers) {
      DoCancelAll(std::move(completer));
    }
  }

  void set_hold_cancel(bool hold) {
    std::lock_guard<std::mutex> _(lock_);
    hold_cancel_ = hold;
  }

  void set_cancel_status(zx_status_t status) {
    std::lock_guard<std::mutex> _(lock_);
    cancel_status_ = status;
  }

  void RequestCompleteAtIndex(size_t index, zx_status_t status, size_t actual) {
    std::vector<fuchsia_hardware_usb_endpoint::Completion> completions;
    std::optional<fidl::ServerBindingRef<fuchsia_hardware_usb_endpoint::Endpoint>> local_binding;
    {
      std::lock_guard<std::mutex> _(lock_);
      ASSERT_LT(index, requests_.size());
      local_binding = binding_ref_;
      auto request = std::move(requests_[index]);
      requests_.erase(requests_.begin() + static_cast<std::ptrdiff_t>(index));
      completions.emplace_back(std::move(fuchsia_hardware_usb_endpoint::Completion()
                                             .request(std::move(request))
                                             .status(status)
                                             .transfer_size(actual)));
    }
    if (local_binding.has_value()) {
      EXPECT_TRUE(fidl::SendEvent(*local_binding)->OnCompletion(std::move(completions)).is_ok());
    }
  }

 private:
  void DoCancelAll(CancelAllCompleter::Async completer, zx_status_t reply_status = ZX_OK) {
    std::vector<fuchsia_hardware_usb_endpoint::Completion> completions;
    std::optional<fidl::ServerBindingRef<fuchsia_hardware_usb_endpoint::Endpoint>> local_binding;
    {
      std::lock_guard<std::mutex> _(lock_);
      local_binding = binding_ref_;
      std::vector<fuchsia_hardware_usb_request::Request> pending_requests = std::move(requests_);
      requests_.clear();
      completions.reserve(pending_requests.size());
      for (auto& request : pending_requests) {
        completions.emplace_back(std::move(fuchsia_hardware_usb_endpoint::Completion()
                                               .request(std::move(request))
                                               .status(ZX_ERR_CANCELED)
                                               .transfer_size(0)));
      }
    }
    if (!completions.empty() && local_binding.has_value()) {
      EXPECT_TRUE(fidl::SendEvent(*local_binding)->OnCompletion(std::move(completions)).is_ok());
    }
    if (reply_status == ZX_OK) {
      completer.Reply(fit::ok());
    } else {
      completer.Reply(fit::error(reply_status));
    }
  }

  zx_status_t cancel_status_ __TA_GUARDED(lock_) = ZX_OK;
  bool hold_cancel_ __TA_GUARDED(lock_) = false;
  bool supports_scatter_gather_ __TA_GUARDED(lock_) = false;
  std::vector<CancelAllCompleter::Async> delayed_cancels_ __TA_GUARDED(lock_);
};

class AdbFakeUsb
    : public fake_usb_endpoint::FakeUsbFidlProvider<fuchsia_hardware_usb_function::UsbFunction,
                                                    DelayedCancelEndpoint> {
 public:
  using Base = fake_usb_endpoint::FakeUsbFidlProvider<fuchsia_hardware_usb_function::UsbFunction,
                                                      DelayedCancelEndpoint>;
  AdbFakeUsb(async_dispatcher_t* dispatcher) : Base(dispatcher), dispatcher_(dispatcher) {}

  void AllocResources(
      fidl::Request<fuchsia_hardware_usb_function::UsbFunction::AllocResources>& request,
      fidl::internal::NaturalCompleter<
          fuchsia_hardware_usb_function::UsbFunction::AllocResources>::Sync& completer) override {
    zx_status_t alloc_status = ZX_OK;
    bool omit_eps = false;
    {
      std::lock_guard<std::mutex> _(lock_);
      alloc_status = alloc_resources_status_;
      omit_eps = omit_endpoints_;
    }
    if (alloc_status != ZX_OK) {
      completer.Reply(fit::error(alloc_status));
      return;
    }

    fuchsia_hardware_usb_function::UsbFunctionAllocResourcesResponse response;
    EXPECT_EQ(request.endpoints().size(), 2u);
    EXPECT_EQ(request.interface_count(), 1u);
    EXPECT_EQ(request.strings().size(), 0u);
    response.interface_nums() = {0};
    if (omit_eps) {
      response.endpoint_addrs() = {kBulkOutEp};
    } else {
      response.endpoint_addrs() = {kBulkOutEp, kBulkInEp};
    }
    response.string_indices() = {};

    size_t count = std::min(request.endpoints().size(), response.endpoint_addrs().size());
    for (size_t i = 0; i < count; i++) {
      uint8_t addr = response.endpoint_addrs()[i];
      if (request.endpoints()[i].endpoint().is_valid()) {
        fake_endpoint(addr).Connect(dispatcher_, std::move(request.endpoints()[i].endpoint()));
        std::lock_guard<std::mutex> _(lock_);
        bound_endpoints_.insert(addr);
      }
    }

    completer.Reply(fit::ok(std::move(response)));
  }

  void Configure(
      fidl::Request<fuchsia_hardware_usb_function::UsbFunction::Configure>& request,
      fidl::internal::NaturalCompleter<fuchsia_hardware_usb_function::UsbFunction::Configure>::Sync&
          completer) override {
    fit::callback<void()> cb;
    {
      std::lock_guard<std::mutex> _(lock_);
      if (configure_status_ != ZX_OK) {
        completer.Reply(fit::error(configure_status_));
        return;
      }
      if (iface_client_.is_valid()) {
        completer.Reply(fit::error(ZX_ERR_ALREADY_BOUND));
        return;
      }
      iface_client_ = std::move(request.iface());
      configured_ = true;
      deconfigured_ = false;
      cb = std::move(on_configured_);
    }
    completer.Reply(fit::ok());
    if (cb) {
      cb();
    }
  }

  void Deconfigure(
      fidl::internal::NaturalCompleter<
          fuchsia_hardware_usb_function::UsbFunction::Deconfigure>::Sync& completer) override {
    fit::callback<void()> cb;
    {
      std::lock_guard<std::mutex> _(lock_);
      deconfigured_ = true;
      deconfigure_count_++;
      configured_ = false;
      if (hold_deconfigure_) {
        delayed_deconfigure_completer_ = completer.ToAsync();
        return;
      }
      cb = std::move(on_deconfigured_);
    }
    completer.Reply(fit::ok());
    if (cb) {
      cb();
    }
  }

  size_t deconfigure_count() const {
    std::lock_guard<std::mutex> _(lock_);
    return deconfigure_count_;
  }

  bool is_configured() const {
    std::lock_guard<std::mutex> _(lock_);
    return configured_;
  }
  void set_hold_deconfigure(bool hold) {
    std::lock_guard<std::mutex> _(lock_);
    hold_deconfigure_ = hold;
  }

  fidl::ClientEnd<fuchsia_hardware_usb_function::UsbFunctionInterface> TakeIfaceClient() {
    std::lock_guard<std::mutex> _(lock_);
    return std::move(iface_client_);
  }

  void set_on_configured(fit::callback<void()> on_configured) {
    bool call_now = false;
    {
      std::lock_guard<std::mutex> _(lock_);
      // Only report "already configured" when a fresh iface client is actually
      // available to hand out. Otherwise WaitConfigured() would re-register and
      // be signalled immediately on every iteration, spinning until the driver
      // finishes teardown and rebinds.
      if (configured_ && iface_client_.is_valid()) {
        call_now = true;
      } else {
        on_configured_ = std::move(on_configured);
      }
    }
    if (call_now && on_configured) {
      on_configured();
    }
  }

  void set_on_deconfigured(fit::callback<void()> on_deconfigured) {
    bool call_now = false;
    {
      std::lock_guard<std::mutex> _(lock_);
      if (deconfigured_) {
        call_now = true;
      } else {
        on_deconfigured_ = std::move(on_deconfigured);
      }
    }
    if (call_now && on_deconfigured) {
      on_deconfigured();
    }
  }

  void DisableEndpoint(
      fidl::Request<fuchsia_hardware_usb_function::UsbFunction::DisableEndpoint>& request,
      fidl::internal::NaturalCompleter<
          fuchsia_hardware_usb_function::UsbFunction::DisableEndpoint>::Sync& completer) override {
    {
      std::scoped_lock _(lock_);
      disabled_endpoints_.push_back(request.endpoint_address());
      if (hold_disable_endpoint_) {
        delayed_disable_endpoints_.emplace_back(request.endpoint_address(), completer.ToAsync());
        return;
      }
    }
    Base::DisableEndpoint(request, completer);
  }

  void ReleaseOneDisableEndpoint() {
    std::optional<
        std::pair<uint8_t, fidl::internal::NaturalCompleter<
                               fuchsia_hardware_usb_function::UsbFunction::DisableEndpoint>::Async>>
        delayed;
    {
      std::scoped_lock _(lock_);
      if (!delayed_disable_endpoints_.empty()) {
        delayed.emplace(std::move(delayed_disable_endpoints_.front()));
        delayed_disable_endpoints_.erase(delayed_disable_endpoints_.begin());
      }
    }
    if (delayed.has_value()) {
      this->fake_endpoint(delayed->first).DisableAndCancelAll();
      delayed->second.Reply(fit::ok());
    }
  }

  void ReleaseDisableEndpoints() {
    decltype(delayed_disable_endpoints_) delayed;
    {
      std::scoped_lock _(lock_);
      delayed = std::move(delayed_disable_endpoints_);
      delayed_disable_endpoints_.clear();
    }
    for (auto& [ep_addr, completer] : delayed) {
      this->fake_endpoint(ep_addr).DisableAndCancelAll();
      completer.Reply(fit::ok());
    }
  }

  void set_hold_disable_endpoint(bool hold) {
    std::scoped_lock _(lock_);
    hold_disable_endpoint_ = hold;
  }

  std::vector<uint8_t> disabled_endpoints() const {
    std::scoped_lock _(lock_);
    return disabled_endpoints_;
  }
  void clear_disabled_endpoints() {
    std::scoped_lock _(lock_);
    disabled_endpoints_.clear();
  }

  void ConfigureEndpoint(
      fidl::Request<fuchsia_hardware_usb_function::UsbFunction::ConfigureEndpoint>& request,
      fidl::internal::NaturalCompleter<
          fuchsia_hardware_usb_function::UsbFunction::ConfigureEndpoint>::Sync& completer)
      override {
    bool fail = false;
    {
      std::lock_guard<std::mutex> _(lock_);
      fail = fail_configure_endpoint_ ||
             (fail_configure_endpoint_addr_.has_value() &&
              *fail_configure_endpoint_addr_ == request.endpoint_address());
    }
    if (fail) {
      completer.Reply(fit::error(ZX_ERR_NO_RESOURCES));
      return;
    }
    Base::ConfigureEndpoint(request, completer);
  }

  void set_fail_configure_endpoint(bool fail) {
    std::lock_guard<std::mutex> _(lock_);
    fail_configure_endpoint_ = fail;
  }

  void set_fail_configure_endpoint_addr(std::optional<uint8_t> ep_addr) {
    std::lock_guard<std::mutex> _(lock_);
    fail_configure_endpoint_addr_ = ep_addr;
  }

  enum class EndpointOpKind : uint8_t {
    kConnect,
    kDisconnect,
  };
  struct EndpointOp {
    EndpointOpKind kind;
    uint8_t ep_addr;
    bool operator==(const EndpointOp&) const = default;
  };

  void ConnectToEndpoint(
      fidl::Request<fuchsia_hardware_usb_function::UsbFunction::ConnectToEndpoint>& request,
      fidl::internal::NaturalCompleter<
          fuchsia_hardware_usb_function::UsbFunction::ConnectToEndpoint>::Sync& completer)
      override {
    zx_status_t fail_status = ZX_OK;
    {
      std::lock_guard<std::mutex> _(lock_);
      endpoint_ops_.push_back({EndpointOpKind::kConnect, request.ep_addr()});
      if (bound_endpoints_.contains(request.ep_addr())) {
        fail_status = ZX_ERR_ALREADY_BOUND;
      } else if (fail_connect_to_endpoint_addr_.has_value() &&
                 *fail_connect_to_endpoint_addr_ == request.ep_addr()) {
        fail_status = connect_to_endpoint_error_status_;
      } else {
        bound_endpoints_.insert(request.ep_addr());
      }
    }
    if (fail_status != ZX_OK) {
      completer.Reply(fit::error(fail_status));
      return;
    }
    fake_endpoint(request.ep_addr()).Connect(dispatcher_, std::move(request.ep()));
    completer.Reply(fit::ok());
  }

  void DisconnectEndpoint(
      fidl::Request<fuchsia_hardware_usb_function::UsbFunction::DisconnectEndpoint>& request,
      fidl::internal::NaturalCompleter<
          fuchsia_hardware_usb_function::UsbFunction::DisconnectEndpoint>::Sync& completer)
      override {
    const uint8_t ep_addr = request.endpoint_address();
    zx_status_t fail_status = ZX_OK;
    {
      std::lock_guard<std::mutex> _(lock_);
      endpoint_ops_.push_back({EndpointOpKind::kDisconnect, ep_addr});
      if (fail_disconnect_endpoint_addr_.has_value() &&
          *fail_disconnect_endpoint_addr_ == ep_addr) {
        fail_status = disconnect_endpoint_error_status_;
      } else {
        bound_endpoints_.erase(ep_addr);
      }
    }
    if (fail_status != ZX_OK) {
      completer.Reply(fit::error(fail_status));
      return;
    }
    fake_endpoint(ep_addr).Disconnect();
    completer.Reply(fit::ok());
  }

  void set_fail_connect_to_endpoint_addr(std::optional<uint8_t> ep_addr,
                                         zx_status_t status = ZX_ERR_NO_RESOURCES) {
    std::lock_guard<std::mutex> _(lock_);
    fail_connect_to_endpoint_addr_ = ep_addr;
    connect_to_endpoint_error_status_ = status;
  }

  void set_fail_disconnect_endpoint_addr(std::optional<uint8_t> ep_addr,
                                         zx_status_t status = ZX_ERR_NOT_SUPPORTED) {
    std::lock_guard<std::mutex> _(lock_);
    fail_disconnect_endpoint_addr_ = ep_addr;
    disconnect_endpoint_error_status_ = status;
  }

  std::vector<uint8_t> endpoints_for_op(EndpointOpKind kind) const {
    std::lock_guard<std::mutex> _(lock_);
    std::vector<uint8_t> addrs;
    for (const EndpointOp& op : endpoint_ops_) {
      if (op.kind == kind) {
        addrs.push_back(op.ep_addr);
      }
    }
    return addrs;
  }

  std::vector<uint8_t> connected_endpoints() const {
    return endpoints_for_op(EndpointOpKind::kConnect);
  }

  std::vector<uint8_t> disconnected_endpoints() const {
    return endpoints_for_op(EndpointOpKind::kDisconnect);
  }

  std::vector<EndpointOp> endpoint_ops() const {
    std::lock_guard<std::mutex> _(lock_);
    return endpoint_ops_;
  }

  void clear_endpoint_ops() {
    std::lock_guard<std::mutex> _(lock_);
    endpoint_ops_.clear();
  }

  void set_alloc_resources_status(zx_status_t status) {
    std::lock_guard<std::mutex> _(lock_);
    alloc_resources_status_ = status;
  }
  void set_configure_status(zx_status_t status) {
    std::lock_guard<std::mutex> _(lock_);
    configure_status_ = status;
  }
  void set_omit_endpoints(bool omit) {
    std::lock_guard<std::mutex> _(lock_);
    omit_endpoints_ = omit;
  }

 private:
  async_dispatcher_t* dispatcher_;
  fidl::ClientEnd<fuchsia_hardware_usb_function::UsbFunctionInterface> iface_client_
      __TA_GUARDED(lock_);
  fit::callback<void()> on_configured_ __TA_GUARDED(lock_);
  fit::callback<void()> on_deconfigured_ __TA_GUARDED(lock_);
  zx_status_t alloc_resources_status_ __TA_GUARDED(lock_) = ZX_OK;
  zx_status_t configure_status_ __TA_GUARDED(lock_) = ZX_OK;
  bool hold_disable_endpoint_ __TA_GUARDED(lock_) = false;
  std::vector<
      std::pair<uint8_t, fidl::internal::NaturalCompleter<
                             fuchsia_hardware_usb_function::UsbFunction::DisableEndpoint>::Async>>
      delayed_disable_endpoints_ __TA_GUARDED(lock_);
  bool omit_endpoints_ __TA_GUARDED(lock_) = false;
  bool fail_configure_endpoint_ __TA_GUARDED(lock_) = false;
  std::optional<uint8_t> fail_configure_endpoint_addr_ __TA_GUARDED(lock_);
  std::optional<uint8_t> fail_connect_to_endpoint_addr_ __TA_GUARDED(lock_);
  zx_status_t connect_to_endpoint_error_status_ __TA_GUARDED(lock_) = ZX_ERR_NO_RESOURCES;
  std::optional<uint8_t> fail_disconnect_endpoint_addr_ __TA_GUARDED(lock_);
  zx_status_t disconnect_endpoint_error_status_ __TA_GUARDED(lock_) = ZX_ERR_NOT_SUPPORTED;
  std::set<uint8_t> bound_endpoints_ __TA_GUARDED(lock_);
  std::vector<EndpointOp> endpoint_ops_ __TA_GUARDED(lock_);
  bool hold_deconfigure_ __TA_GUARDED(lock_) = false;
  std::optional<fidl::internal::NaturalCompleter<
      fuchsia_hardware_usb_function::UsbFunction::Deconfigure>::Async>
      delayed_deconfigure_completer_ __TA_GUARDED(lock_);
  bool deconfigured_ __TA_GUARDED(lock_) = false;
  size_t deconfigure_count_ __TA_GUARDED(lock_) = 0;
  bool configured_ __TA_GUARDED(lock_) = false;
  std::vector<uint8_t> disabled_endpoints_ __TA_GUARDED(lock_);
  mutable std::mutex lock_;
};

class UsbAdbEnvironment : public fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    async_dispatcher_t* dispatcher = fdf::Dispatcher::GetCurrent()->async_dispatcher();
    fake_dev_.emplace(dispatcher);

    fake_dev_->set_alloc_resources_status(alloc_resources_status_);
    fake_dev_->set_configure_status(configure_status_);
    fake_dev_->set_omit_endpoints(omit_endpoints_);
    if (bulk_in_scatter_gather_) {
      fake_dev_->fake_endpoint(kBulkInEp).set_supports_scatter_gather(true);
    }

    fuchsia_hardware_usb_function::UsbFunctionService::InstanceHandler handler({
        .device = usb_function_bindings_.CreateHandler(&*fake_dev_, dispatcher,
                                                       fidl::kIgnoreBindingClosure),
    });
    EXPECT_TRUE(
        to_driver_vfs
            .AddService<fuchsia_hardware_usb_function::UsbFunctionService>(std::move(handler))
            .is_ok());

    return zx::ok();
  }

  void set_alloc_resources_status(zx_status_t status) { alloc_resources_status_ = status; }
  void set_configure_status(zx_status_t status) { configure_status_ = status; }
  void set_omit_endpoints(bool omit) { omit_endpoints_ = omit; }
  void set_bulk_in_scatter_gather(bool enabled) { bulk_in_scatter_gather_ = enabled; }

  void CancelAllUsbRequests() {
    if (!fake_dev_.has_value()) {
      return;
    }
    while (fake_dev_->fake_endpoint(kBulkOutEp).pending_request_count() > 0) {
      fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_ERR_CANCELED, 0);
    }
    while (fake_dev_->fake_endpoint(kBulkInEp).pending_request_count() > 0) {
      fake_dev_->fake_endpoint(kBulkInEp).RequestComplete(ZX_ERR_CANCELED, 0);
    }
  }

  std::optional<AdbFakeUsb> fake_dev_;
  fidl::ServerBindingGroup<fuchsia_hardware_usb_function::UsbFunction> usb_function_bindings_;
  zx_status_t alloc_resources_status_ = ZX_OK;
  zx_status_t configure_status_ = ZX_OK;
  bool omit_endpoints_ = false;
  bool bulk_in_scatter_gather_ = false;
};

class UsbAdbTestConfig final {
 public:
  using DriverType = UsbAdbDevice;
  using EnvironmentType = UsbAdbEnvironment;
};

class EventHandler : public fidl::WireSyncEventHandler<fadb::UsbAdbImpl> {
 public:
  ~EventHandler() { EXPECT_TRUE(expected_statuses_.empty()); }

  void OnStatusChanged(fidl::WireEvent<fadb::UsbAdbImpl::OnStatusChanged>* event) override {
    ASSERT_FALSE(expected_statuses_.empty());
    EXPECT_EQ(event->status, expected_statuses_.front());
    expected_statuses_.pop();
  }

  std::queue<fadb::StatusFlags> expected_statuses_;
};

class UsbAdbTest : public testing::Test {
 public:
  void ReadInspect(const inspect::Inspector& inspector) {
    hierarchy_ = usb_inspect::ReadHierarchyFromInspector(inspector);
  }
  const inspect::Hierarchy& hierarchy() const { return *hierarchy_; }

  std::optional<inspect::Hierarchy> hierarchy_;

  struct ExternalAdbClients {
    fidl::ClientEnd<fadb::UsbAdbImpl> adb;
    fidl::ClientEnd<fuchsia_hardware_usb_endpoint::Endpoint> bulk_out;
    fidl::ClientEnd<fuchsia_hardware_usb_endpoint::Endpoint> bulk_in;
  };

  ExternalAdbClients StartExternalAdb() {
    auto [adb_client, adb_server] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
    auto [out_client, out_server] =
        fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    auto [in_client, in_server] =
        fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    auto start_res =
        client_->StartAdb(std::move(adb_server), std::move(out_server), std::move(in_server));
    EXPECT_TRUE(start_res.ok());
    if (start_res.ok()) {
      EXPECT_TRUE(start_res->is_ok());
    }
    return ExternalAdbClients{
        .adb = std::move(adb_client),
        .bulk_out = std::move(out_client),
        .bulk_in = std::move(in_client),
    };
  }

  void ConfigureExternalUsb() {
    WaitConfigured();
    ASSERT_TRUE(iface_client_
                    ->SetConfigured({{
                        .configured = true,
                        .speed = fdescriptor::UsbSpeed::kHigh,
                    }})
                    .is_ok());
    WaitForState(State::kOnline);
  }

  void WaitEndpointsClosed(const zx::channel& out_channel, const zx::channel& in_channel) {
    driver_test_.runtime().RunUntil([&]() {
      return out_channel.wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite_past(), nullptr) ==
                 ZX_OK &&
             in_channel.wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite_past(), nullptr) ==
                 ZX_OK;
    });
  }

  fidl::WireSyncClient<fadb::UsbAdbImpl> NormalStartAdb() {
    auto [client_end, server_end] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
    auto start_res = client_->StartAdb(std::move(server_end), {}, {});
    EXPECT_TRUE(start_res.ok());
    EXPECT_TRUE(start_res->is_ok());
    WaitConfigured();
    EnableUsb();

    return fidl::WireSyncClient<fadb::UsbAdbImpl>(std::move(client_end));
  }

  void SetUp() override {
    ASSERT_EQ(driver_test_.StartDriver().status_value(), ZX_OK);

    driver_test_.runtime().RunUntil([&]() {
      bool ready = false;
      driver_test_.RunInEnvironmentTypeContext(
          [&](UsbAdbEnvironment& env) { ready = env.fake_dev_->is_configured(); });
      return ready;
    });

    auto device = driver_test_.Connect<fadb::Service::Adb>();
    EXPECT_EQ(device.status_value(), ZX_OK);
    client_.Bind(std::move(device.value()));

    driver_test_.RunInDriverContext([&](UsbAdbDevice& dev) {
      EXPECT_EQ(dev.bulk_out_addr(), kBulkOutEp);
      EXPECT_EQ(dev.bulk_in_addr(), kBulkInEp);
    });
  }

  void TearDown() override {
    client_ = {};
    iface_client_ = {};

    SafeStopDriver();

    driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
      if (env.fake_dev_.has_value()) {
        env.fake_dev_->set_on_configured(nullptr);
        env.fake_dev_->set_on_deconfigured(nullptr);
        env.fake_dev_.reset();
      }
      env.usb_function_bindings_.RemoveAll();
    });

    driver_test_.runtime().RunUntilIdle();
  }

  void EnsureIfaceBound() { WaitConfigured(); }

  void EnableUsb() {
    EnsureIfaceBound();
    ASSERT_TRUE(iface_client_.is_valid());
    fidl::Result result = iface_client_->SetConfigured({{
        .configured = true,
        .speed = fdescriptor::UsbSpeed::kFull,
    }});
    EXPECT_TRUE(result.is_ok()) << result.error_value().FormatDescription();

    driver_test_.runtime().RunUntil([&]() {
      size_t count = 0;
      driver_test_.RunInEnvironmentTypeContext([&count](UsbAdbEnvironment& env) {
        count = env.fake_dev_->fake_endpoint(kBulkOutEp).pending_request_count();
      });
      bool is_online = false;
      driver_test_.RunInDriverContext([&is_online](UsbAdbDevice& dev) {
        is_online = (UsbAdbTestHelper::state(dev) == State::kOnline);
      });
      return (count == kBulkRxCount) && is_online;
    });
  }

  void WaitConfigured() {
    if (iface_client_.is_valid()) {
      return;
    }
    fidl::ClientEnd<fuchsia_hardware_usb_function::UsbFunctionInterface> iface_client;
    for (;;) {
      libsync::Completion configured;
      driver_test_.RunInEnvironmentTypeContext(
          [&iface_client, &configured](UsbAdbEnvironment& env) {
            if (!env.fake_dev_.has_value()) {
              return;
            }
            iface_client = env.fake_dev_->TakeIfaceClient();
            if (iface_client.is_valid()) {
              env.fake_dev_->set_on_configured(nullptr);
              return;
            }
            env.fake_dev_->set_on_configured([&configured]() { configured.Signal(); });
          });
      if (iface_client.is_valid()) {
        iface_client_.Bind(std::move(iface_client));
        return;
      }
      configured.Wait();
      driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
        if (env.fake_dev_.has_value()) {
          env.fake_dev_->set_on_configured(nullptr);
        }
      });
    }
  }

  void SafeStopDriver() {
    if (driver_stopped_) {
      return;
    }
    driver_test_.runtime().RunUntilIdle();
    driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
      if (env.fake_dev_.has_value()) {
        env.fake_dev_->set_hold_disable_endpoint(false);
        env.fake_dev_->ReleaseDisableEndpoints();
      }
    });
    CancelAllUsbRequestsOnDeconfigure();
    EXPECT_TRUE(driver_test_.StopDriver().is_ok());
    driver_stopped_ = true;
  }

  void WaitForState(State target_state) {
    driver_test_.runtime().RunUntil([&]() {
      bool match = false;
      driver_test_.RunInDriverContext(
          [&](UsbAdbDevice& dev) { match = (UsbAdbTestHelper::state(dev) == target_state); });
      return match;
    });
  }

  void WaitForPendingStartAdb() {
    driver_test_.runtime().RunUntil([&] {
      bool pending = false;
      driver_test_.RunInDriverContext(
          [&](UsbAdbDevice& dev) { pending = UsbAdbTestHelper::has_pending_start_adb(dev); });
      return pending;
    });
  }

  void ExpectHandleOneEventSafe(fidl::WireSyncClient<fadb::UsbAdbImpl>& client,
                                EventHandler& handler) {
    while (true) {
      auto result = client.HandleOneEvent(handler);
      if (result.status() == ZX_ERR_PEER_CLOSED) {
        break;
      }
      ASSERT_EQ(result.status(), ZX_OK);
      if (handler.expected_statuses_.empty()) {
        break;
      }
    }
  }

  void SendTestData(fidl::WireSyncClient<fadb::UsbAdbImpl>& usb_impl, size_t size) {
    std::vector<uint8_t> test_data(size);

    driver_test_.RunInEnvironmentTypeContext([&test_data](UsbAdbEnvironment& env) {
      for (uint32_t i = 0; i < test_data.size() / kVmoDataSize; i++) {
        env.fake_dev_->fake_endpoint(kBulkInEp).RequestComplete(ZX_OK, kVmoDataSize);
      }
      if (test_data.size() % kVmoDataSize) {
        env.fake_dev_->fake_endpoint(kBulkInEp).RequestComplete(ZX_OK,
                                                                test_data.size() % kVmoDataSize);
      }
    });

    auto result = usb_impl->QueueTx(
        fidl::VectorView<uint8_t>::FromExternal(test_data.data(), test_data.size()));
    ASSERT_TRUE(result.ok());
    ASSERT_TRUE(result->is_ok());

    driver_test_.runtime().RunUntil([&] {
      bool empty = false;
      driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
        empty = (env.fake_dev_->fake_endpoint(kBulkInEp).pending_request_count() == 0u);
      });
      if (!empty) {
        return false;
      }
      driver_test_.RunInDriverContext([&](UsbAdbDevice& dev) {
        empty = (UsbAdbTestHelper::BulkInEpPendingRequests(dev) == 0u);
      });
      return empty;
    });
  }

  void ExpectReceiveData(size_t size) {
    driver_test_.RunInEnvironmentTypeContext([size](UsbAdbEnvironment& env) {
      env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, size);
    });
  }

  // Runs until |count| requests are queued on the fake bulk IN endpoint.
  void WaitForBulkInPending(size_t count) {
    driver_test_.runtime().RunUntil([&]() {
      size_t pending = 0;
      driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
        pending = env.fake_dev_->fake_endpoint(kBulkInEp).pending_request_count();
      });
      return pending == count;
    });
  }

  // Returns whether usb-adb-function's Inspect event history contains |expected_event|.
  bool HasFunctionEvent(const std::string& expected_event) {
    inspect::Inspector inspector;
    driver_test_.RunInDriverContext(
        [&](UsbAdbDevice& dev) { inspector = UsbAdbTestHelper::GetInspector(dev); });
    ReadInspect(inspector);
    const auto* event_history = hierarchy().GetByPath({"usb-adb-function", "event_history"});
    if (event_history == nullptr) {
      return false;
    }
    for (const auto& child : event_history->children()) {
      const auto* event_prop = child.node().get_property<inspect::StringPropertyValue>("event");
      if (event_prop != nullptr && event_prop->value() == expected_event) {
        return true;
      }
    }
    return false;
  }

  // Queues |data| on |usb_impl| after arranging for its bulk IN request to complete, and waits for
  // the transfer to finish.
  void SendTxData(fidl::WireSyncClient<fadb::UsbAdbImpl>& usb_impl, std::vector<uint8_t> data) {
    driver_test_.RunInEnvironmentTypeContext([size = data.size()](UsbAdbEnvironment& env) {
      env.fake_dev_->fake_endpoint(kBulkInEp).RequestComplete(ZX_OK, size);
    });
    auto result =
        usb_impl->QueueTx(fidl::VectorView<uint8_t>::FromExternal(data.data(), data.size()));
    ASSERT_TRUE(result.ok());
    ASSERT_TRUE(result->is_ok());
  }

  // Simulates the host starting an adb session: the host's CNXN is passed to the client, and the
  // device replies. Defined below, after the adb header helpers.
  void StartHostSession(fidl::WireSyncClient<fadb::UsbAdbImpl>& usb_impl);

  // Safety net that drains any fake endpoint requests still outstanding at
  // deconfigure time. The driver now issues its own CancelAll() at the start of
  // teardown, which is what actually drains requests, and Deconfigure() only runs
  // once all requests have already been returned. This therefore matters only via
  // set_on_deconfigured()'s immediate-callback path, when a previous teardown has
  // already set deconfigured_.
  void CancelAllUsbRequestsOnDeconfigure() {
    driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
      if (env.fake_dev_.has_value()) {
        env.fake_dev_->set_on_deconfigured([&]() { env.CancelAllUsbRequests(); });
      }
    });
  }

  fdf_testing::BackgroundDriverTest<UsbAdbTestConfig> driver_test_;
  fidl::WireSyncClient<fadb::Device> client_;
  fidl::SyncClient<fuchsia_hardware_usb_function::UsbFunctionInterface> iface_client_;
  bool driver_stopped_ = false;
};

TEST_F(UsbAdbTest, StartStop) {
  auto [client_end, server_end] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  EXPECT_TRUE(client_->StartAdb(std::move(server_end), {}, {}).ok());
  auto usb_impl = fidl::WireSyncClient<fadb::UsbAdbImpl>(std::move(client_end));

  EventHandler handler;

  EnableUsb();

  handler.expected_statuses_.push(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  libsync::Completion stop_requested;
  driver_test_.RunInEnvironmentTypeContext([&stop_requested](UsbAdbEnvironment& env) {
    env.fake_dev_->set_on_deconfigured([&stop_requested]() { stop_requested.Signal(); });
  });

  std::atomic<bool> stop_finished = false;
  auto dev_client_end = client_.TakeClientEnd();
  fidl::WireClient async_client(std::move(dev_client_end),
                                fdf::Dispatcher::GetCurrent()->async_dispatcher());

  async_client->StopAdb().ThenExactlyOnce([&stop_finished](auto& result) {
    EXPECT_TRUE(result.ok() || result.status() == ZX_ERR_PEER_CLOSED);
    stop_finished = true;
  });

  driver_test_.RunInEnvironmentTypeContext(
      [&](UsbAdbEnvironment& env) { env.CancelAllUsbRequests(); });
  driver_test_.runtime().RunUntil([&]() { return stop_finished.load(); });

  driver_test_.RunInEnvironmentTypeContext(
      [&](UsbAdbEnvironment& env) { env.fake_dev_->set_on_deconfigured(nullptr); });

  usb_impl = {};
  async_client = {};

  SafeStopDriver();
}

TEST_F(UsbAdbTest, StopDriverWhileConnected) {
  auto usb_impl = NormalStartAdb();

  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);

  ExpectHandleOneEventSafe(usb_impl, handler);

  CancelAllUsbRequestsOnDeconfigure();
  usb_impl = {};

  SafeStopDriver();
}

TEST_F(UsbAdbTest, UsbStackRequestsStop) {
  auto usb_impl = NormalStartAdb();

  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);

  ExpectHandleOneEventSafe(usb_impl, handler);

  auto iface_client_end = iface_client_.TakeClientEnd();
  fidl::WireClient async_iface(std::move(iface_client_end),
                               fdf::Dispatcher::GetCurrent()->async_dispatcher());

  std::atomic<bool> set_configured_finished = false;
  async_iface->SetConfigured(false, fuchsia_hardware_usb_descriptor::wire::UsbSpeed::kFull)
      .ThenExactlyOnce([&](auto& result) {
        EXPECT_TRUE(result.ok() || result.status() == ZX_ERR_PEER_CLOSED);
        set_configured_finished = true;
      });

  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.CancelAllUsbRequests(); });

  handler.expected_statuses_.emplace(0);

  ExpectHandleOneEventSafe(usb_impl, handler);

  usb_impl = {};

  driver_test_.runtime().RunUntil([&] { return set_configured_finished.load(); });

  SafeStopDriver();
}

TEST_F(UsbAdbTest, SendAdbMessage) {
  auto usb_impl = NormalStartAdb();

  ASSERT_NO_FATAL_FAILURE(SendTestData(usb_impl, kVmoDataSize - 2));
  ASSERT_NO_FATAL_FAILURE(SendTestData(usb_impl, kVmoDataSize));
  ASSERT_NO_FATAL_FAILURE(SendTestData(usb_impl, kVmoDataSize + 2));
  ASSERT_NO_FATAL_FAILURE(SendTestData(usb_impl, kVmoDataSize * (kBulkTxCount - 2) + 2));
  ASSERT_NO_FATAL_FAILURE(SendTestData(usb_impl, kVmoDataSize * (kBulkTxCount - 1) + 2));

  SafeStopDriver();
}

TEST_F(UsbAdbTest, RecvAdbMessage) {
  constexpr uint32_t kReceiveSize = kVmoDataSize - 2;
  auto usb_impl = NormalStartAdb();

  auto dev_client_end = usb_impl.TakeClientEnd();
  fidl::WireClient async_usb(std::move(dev_client_end),
                             fdf::Dispatcher::GetCurrent()->async_dispatcher());

  std::atomic<bool> completed = false;
  size_t actual_size = 0;
  zx_status_t response_status = ZX_ERR_INTERNAL;
  async_usb->Receive().ThenExactlyOnce([&](auto& response) {
    completed = true;
    response_status = response.status();
    if (response.ok()) {
      actual_size = response.value().value()->data.size();
    }
  });

  driver_test_.runtime().RunUntilIdle();

  EXPECT_NO_FATAL_FAILURE(ExpectReceiveData(kReceiveSize));
  driver_test_.runtime().RunUntil([&] { return completed.load(); });
  EXPECT_EQ(response_status, ZX_OK);
  EXPECT_EQ(actual_size, kReceiveSize);

  SafeStopDriver();
}

// Returns an adb packet header (struct amessage) for |command| with a valid magic.
std::vector<uint8_t> AdbHeader(uint32_t command, uint32_t data_length = 0) {
  const uint32_t fields[] = {
      command, 0x01000001, 256 * 1024, data_length, 0, command ^ 0xffffffff,
  };
  std::vector<uint8_t> header(sizeof(fields));
  memcpy(header.data(), fields, sizeof(fields));
  return header;
}

constexpr uint32_t kAdbCnxn = 0x4e584e43;
constexpr uint32_t kAdbWrte = 0x45545257;
constexpr uint32_t kAdbAuth = 0x48545541;
constexpr uint32_t kAdbStls = 0x534c5453;

// Queues |data| on |usb_impl|. Sets |*ok| to whether the QueueTx succeeded, then sets |*done|.
void QueueTxAsync(fidl::WireClient<fadb::UsbAdbImpl>& usb_impl, std::vector<uint8_t>& data,
                  std::atomic<bool>* done, std::atomic<bool>* ok = nullptr) {
  usb_impl->QueueTx(fidl::VectorView<uint8_t>::FromExternal(data.data(), data.size()))
      .ThenExactlyOnce([done, ok](auto& result) {
        if (ok != nullptr) {
          *ok = result.ok() && result->is_ok();
        }
        *done = true;
      });
}

// Issues |count| Receive() calls on |usb_impl| and appends the received sizes to |*sizes|.
void ReceiveAsync(fidl::WireClient<fadb::UsbAdbImpl>& usb_impl, size_t count,
                  std::vector<size_t>* sizes, std::atomic<size_t>* received) {
  for (size_t i = 0; i < count; ++i) {
    usb_impl->Receive().ThenExactlyOnce([sizes, received](auto& response) {
      ASSERT_TRUE(response.ok());
      ASSERT_TRUE(response->is_ok());
      sizes->push_back(response->value()->data.size());
      (*received)++;
    });
  }
}

void UsbAdbTest::StartHostSession(fidl::WireSyncClient<fadb::UsbAdbImpl>& usb_impl) {
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, AdbHeader(kAdbCnxn));
  });
  auto result = usb_impl->Receive();
  ASSERT_TRUE(result.ok());
  ASSERT_TRUE(result->is_ok());
  ASSERT_EQ(result->value()->data.size(), AdbHeader(kAdbCnxn).size());

  ASSERT_NO_FATAL_FAILURE(SendTestData(usb_impl, 100));
}

TEST_F(UsbAdbTest, CnxnAtPacketBoundaryWithTxIdleResetsSessionInPlace) {
  auto usb_impl_sync = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl_sync, handler);

  // The host starts a session and the device replies, leaving nothing in flight.
  ASSERT_NO_FATAL_FAILURE(StartHostSession(usb_impl_sync));

  auto usb_impl = fidl::WireClient<fadb::UsbAdbImpl>(
      usb_impl_sync.TakeClientEnd(), fdf::Dispatcher::GetCurrent()->async_dispatcher());

  constexpr uint32_t kBannerSize = 32;
  std::vector<uint8_t> new_cnxn_hdr = AdbHeader(kAdbCnxn, kBannerSize);
  std::vector<uint8_t> new_cnxn_banner(kBannerSize, 'h');
  std::vector<uint8_t> stale_wrte_hdr = AdbHeader(kAdbWrte, 22);
  std::vector<uint8_t> stale_wrte_payload(22, 0xcd);

  // Queues |data| and checks that it is dropped with ZX_OK, rather than sent ahead of the answer to
  // the new CNXN.
  auto expect_tx_dropped = [&](std::vector<uint8_t>& data) {
    std::atomic<bool> done = false;
    std::atomic<bool> ok = false;
    QueueTxAsync(usb_impl, data, &done, &ok);
    driver_test_.runtime().RunUntil([&]() { return done.load(); });
    EXPECT_TRUE(ok.load());
    driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
      EXPECT_EQ(env.fake_dev_->fake_endpoint(kBulkInEp).pending_request_count(), 0u);
    });
  };

  // The idle host adb server is restarted three times in a row, as test frameworks do between
  // tests, and the client answers each new CNXN differently. Each time, the new server sends a CNXN
  // header and its banner at a clean bulk OUT packet boundary. With nothing in flight in either
  // direction, the driver resets the session in place: it does not restart USB and passes the CNXN
  // to the client.
  for (uint32_t answer : {kAdbAuth, kAdbStls, kAdbCnxn}) {
    SCOPED_TRACE(testing::Message() << "answer command " << answer);
    std::vector<uint8_t> answer_hdr = AdbHeader(answer, 16);
    std::vector<uint8_t> answer_payload(16, 'd');
    std::atomic<size_t> rx_count = 0;
    std::vector<size_t> rx_sizes;

    // 1. Until the client has received the whole CNXN, anything it queues belongs to the previous
    // session, even an answer to a CNXN.
    driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
      env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, new_cnxn_hdr);
    });
    driver_test_.runtime().RunUntil([&]() {
      size_t pending_replies = 0;
      driver_test_.RunInDriverContext(
          [&](UsbAdbDevice& dev) { pending_replies = UsbAdbTestHelper::PendingRepliesCount(dev); });
      return pending_replies == 1u;
    });
    expect_tx_dropped(answer_hdr);
    ReceiveAsync(usb_impl, 1, &rx_sizes, &rx_count);
    driver_test_.runtime().RunUntil([&]() { return rx_count.load() == 1u; });
    expect_tx_dropped(answer_hdr);
    driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
      env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, new_cnxn_banner);
    });
    ReceiveAsync(usb_impl, 1, &rx_sizes, &rx_count);
    driver_test_.runtime().RunUntil([&]() { return rx_count.load() == 2u; });
    EXPECT_EQ(rx_sizes, (std::vector<size_t>{kAdbHeaderSize, kBannerSize}));

    // 2. Packets for the previous session that the client queues before it answers the new CNXN
    // are dropped. That includes a header whose payload never comes, because adbd cancelled its
    // queued writes when it received the new CNXN.
    expect_tx_dropped(stale_wrte_hdr);
    expect_tx_dropped(stale_wrte_payload);
    expect_tx_dropped(stale_wrte_hdr);

    // 3. The client's answer to the new CNXN (CNXN, AUTH or STLS) is sent on bulk IN.
    std::atomic<bool> answer_hdr_done = false;
    std::atomic<bool> answer_hdr_ok = false;
    std::atomic<bool> answer_payload_done = false;
    std::atomic<bool> answer_payload_ok = false;
    QueueTxAsync(usb_impl, answer_hdr, &answer_hdr_done, &answer_hdr_ok);
    QueueTxAsync(usb_impl, answer_payload, &answer_payload_done, &answer_payload_ok);
    WaitForBulkInPending(2);
    driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
      env.fake_dev_->fake_endpoint(kBulkInEp).RequestComplete(ZX_OK, answer_hdr.size());
      env.fake_dev_->fake_endpoint(kBulkInEp).RequestComplete(ZX_OK, answer_payload.size());
    });
    driver_test_.runtime().RunUntil(
        [&]() { return answer_hdr_done.load() && answer_payload_done.load(); });
    EXPECT_TRUE(answer_hdr_ok.load());
    EXPECT_TRUE(answer_payload_ok.load());
  }

  driver_test_.RunInDriverContext(
      [](UsbAdbDevice& dev) { EXPECT_EQ(UsbAdbTestHelper::state(dev), State::kOnline); });
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_EQ(env.fake_dev_->deconfigure_count(), 0u); });
  EXPECT_TRUE(HasFunctionEvent("host_reconnected: CNXN in-place"));
  EXPECT_FALSE(HasFunctionEvent("reset_usb_on_stop"));

  usb_impl = {};
  SafeStopDriver();
}

TEST_F(UsbAdbTest, CnxnBeforeClientAnswersPreviousCnxnRestartsUsb) {
  auto usb_impl = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);
  ASSERT_NO_FATAL_FAILURE(StartHostSession(usb_impl));

  // 1. A restarted host adb server's CNXN resets the session in place, and the client receives it.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, AdbHeader(kAdbCnxn));
  });
  auto rx = usb_impl->Receive();
  ASSERT_TRUE(rx.ok());
  ASSERT_TRUE(rx->is_ok());
  EXPECT_EQ(rx->value()->data.size(), kAdbHeaderSize);

  // 2. The server is restarted again before the client answers that CNXN. The answer would go to
  // the new server, so the driver restarts USB.
  handler.expected_statuses_.emplace(0);
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, AdbHeader(kAdbCnxn));
  });
  ExpectHandleOneEventSafe(usb_impl, handler);
  EXPECT_EQ(usb_impl.HandleOneEvent(handler).status(), ZX_ERR_PEER_CLOSED);

  WaitForState(State::kAwaitingUsbConnection);
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_EQ(env.fake_dev_->deconfigure_count(), 1u); });
  EXPECT_TRUE(HasFunctionEvent("host_reconnected: CNXN in-place"));
  EXPECT_TRUE(HasFunctionEvent("host_reconnected: CNXN tx-busy"));

  usb_impl = {};
  SafeStopDriver();
}

TEST_F(UsbAdbTest, CnxnWhileBulkInBusyRestartsUsb) {
  auto usb_impl_sync = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl_sync, handler);
  ASSERT_NO_FATAL_FAILURE(StartHostSession(usb_impl_sync));

  auto usb_impl = fidl::WireClient<fadb::UsbAdbImpl>(
      usb_impl_sync.TakeClientEnd(), fdf::Dispatcher::GetCurrent()->async_dispatcher());

  // 1. The device is sending a packet when the host adb server is killed, so the packet is left
  // unread on bulk IN. The new host connection may read it before its CNXN arrives.
  std::vector<uint8_t> stale_wrte_hdr = AdbHeader(kAdbWrte, 22);
  std::vector<uint8_t> stale_wrte_payload(22, 0xcd);
  std::atomic<bool> stale_hdr_done = false;
  std::atomic<bool> stale_payload_done = false;
  QueueTxAsync(usb_impl, stale_wrte_hdr, &stale_hdr_done);
  QueueTxAsync(usb_impl, stale_wrte_payload, &stale_payload_done);
  WaitForBulkInPending(2);

  // 2. The new host connection's CNXN arrives at a clean bulk OUT packet boundary. Because bulk IN
  // is busy, the driver restarts USB.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, AdbHeader(kAdbCnxn));
  });
  WaitForState(State::kAwaitingUsbConnection);
  driver_test_.runtime().RunUntil(
      [&]() { return stale_hdr_done.load() && stale_payload_done.load(); });
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_EQ(env.fake_dev_->deconfigure_count(), 1u); });
  EXPECT_TRUE(HasFunctionEvent("host_reconnected: CNXN tx-busy"));
  EXPECT_FALSE(HasFunctionEvent("host_reconnected: CNXN in-place"));

  usb_impl = {};
  SafeStopDriver();
}

TEST_F(UsbAdbTest, CnxnWhileOutgoingPacketIsIncompleteRestartsUsb) {
  auto usb_impl = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);
  ASSERT_NO_FATAL_FAILURE(StartHostSession(usb_impl));

  // 1. The client has sent the header of a WRTE packet but not yet queued its payload when the host
  // adb server is killed. A new host connection would receive the payload without its header.
  ASSERT_NO_FATAL_FAILURE(SendTxData(usb_impl, AdbHeader(kAdbWrte, 100)));
  WaitForBulkInPending(0);

  // 2. The new host connection's CNXN arrives at a clean bulk OUT packet boundary while bulk IN is
  // idle. Because the outgoing packet is incomplete, the driver restarts USB.
  handler.expected_statuses_.emplace(0);
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, AdbHeader(kAdbCnxn));
  });
  ExpectHandleOneEventSafe(usb_impl, handler);
  EXPECT_EQ(usb_impl.HandleOneEvent(handler).status(), ZX_ERR_PEER_CLOSED);

  WaitForState(State::kAwaitingUsbConnection);
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_EQ(env.fake_dev_->deconfigure_count(), 1u); });
  EXPECT_TRUE(HasFunctionEvent("host_reconnected: CNXN tx-busy"));

  usb_impl = {};
  SafeStopDriver();
}

TEST_F(UsbAdbTest, CnxnDuringIncompletePayloadRestartsUsb) {
  auto usb_impl = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  // The host starts a session and the device replies.
  ASSERT_NO_FATAL_FAILURE(StartHostSession(usb_impl));

  // The host begins sending a WRTE packet with a 2048-byte payload, delivers the header and the
  // first 1024 bytes, and is then killed before sending the remaining 1024 bytes.
  std::vector<uint8_t> wrte_hdr = AdbHeader(kAdbWrte, 2048);
  std::vector<uint8_t> partial_payload(1024, 0xef);
  driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, wrte_hdr);
    env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, partial_payload);
  });
  for (size_t expected_len : {kAdbHeaderSize, partial_payload.size()}) {
    auto rx = usb_impl->Receive();
    ASSERT_TRUE(rx.ok());
    ASSERT_TRUE(rx->is_ok());
    EXPECT_EQ(rx->value()->data.size(), expected_len);
  }

  // The restarted host adb server sends a new CNXN while the client's packet reader is still
  // waiting for the remaining 1024 bytes of the interrupted WRTE payload. The driver restarts USB.
  handler.expected_statuses_.emplace(0);
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, AdbHeader(kAdbCnxn));
  });
  ExpectHandleOneEventSafe(usb_impl, handler);
  EXPECT_EQ(usb_impl.HandleOneEvent(handler).status(), ZX_ERR_PEER_CLOSED);

  WaitForState(State::kAwaitingUsbConnection);
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_EQ(env.fake_dev_->deconfigure_count(), 1u); });
  EXPECT_TRUE(HasFunctionEvent("host_reconnected: CNXN rx-busy"));

  usb_impl = {};
  SafeStopDriver();
}

// Regression test for a reconnect loop: each new host connection received the start of the
// client's reply to the previous connection's CNXN, and the in-place reset for its own CNXN then
// dropped the rest of that reply, breaking the host's packet framing and making it reconnect again.
TEST_F(UsbAdbTest, CnxnWithUndeliveredBulkOutDataRestartsUsb) {
  auto usb_impl = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);
  ASSERT_NO_FATAL_FAILURE(StartHostSession(usb_impl));

  // 1. The previous host connection sent a WRTE that the client has not read yet...
  std::vector<uint8_t> wrte_hdr = AdbHeader(kAdbWrte, 10);
  std::vector<uint8_t> wrte_payload(10, 0xab);
  driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, wrte_hdr);
    env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, wrte_payload);
  });
  driver_test_.runtime().RunUntil([&]() {
    size_t pending_replies = 0;
    driver_test_.RunInDriverContext(
        [&](UsbAdbDevice& dev) { pending_replies = UsbAdbTestHelper::PendingRepliesCount(dev); });
    return pending_replies == 2u;
  });

  // 2. ...when a new host connection's CNXN arrives at a packet boundary. Because bulk OUT data is
  // still waiting for the client, the driver restarts USB.
  handler.expected_statuses_.emplace(0);
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, AdbHeader(kAdbCnxn));
  });
  ExpectHandleOneEventSafe(usb_impl, handler);
  EXPECT_EQ(usb_impl.HandleOneEvent(handler).status(), ZX_ERR_PEER_CLOSED);

  WaitForState(State::kAwaitingUsbConnection);
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_EQ(env.fake_dev_->deconfigure_count(), 1u); });
  EXPECT_TRUE(HasFunctionEvent("host_reconnected: CNXN rx-busy"));

  usb_impl = {};
  SafeStopDriver();
}

// Returns |stale_bytes| of filler followed by |tail|, as the device receives it when the host's
// previous transfer was interrupted partway through a request.
std::vector<uint8_t> AfterStaleData(size_t stale_bytes, const std::vector<uint8_t>& tail) {
  std::vector<uint8_t> data(stale_bytes, 0xab);
  data.insert(data.end(), tail.begin(), tail.end());
  return data;
}

TEST_F(UsbAdbTest, CnxnAfterInterruptedTransferRestartsUsb) {
  auto usb_impl = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  // The host starts a session and the device replies.
  ASSERT_NO_FATAL_FAILURE(StartHostSession(usb_impl));

  // The host adb server is killed after two packets of a transfer, and the restarted server's CNXN
  // completes the same request. The driver still recognizes the CNXN and restarts USB.
  handler.expected_statuses_.emplace(0);
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp)
        .RequestComplete(ZX_OK, AfterStaleData(2 * kBulkMaxPacket, AdbHeader(kAdbCnxn)));
  });
  ExpectHandleOneEventSafe(usb_impl, handler);
  EXPECT_EQ(usb_impl.HandleOneEvent(handler).status(), ZX_ERR_PEER_CLOSED);

  WaitForState(State::kAwaitingUsbConnection);
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_EQ(env.fake_dev_->deconfigure_count(), 1u); });
  // Nothing else is in flight, so only the stale data in front of the CNXN makes bulk OUT busy.
  EXPECT_TRUE(HasFunctionEvent("host_reconnected: CNXN rx-busy"));

  usb_impl = {};
  SafeStopDriver();
}

// Some hosts send a packet's header and payload in one transfer, or more than one packet in a
// transfer, e.g. when they don't end a payload that fills whole USB packets with a zero-length
// packet. The driver still tracks where packets start.
TEST_F(UsbAdbTest, CnxnAfterCoalescedPacketsRestartsUsb) {
  auto usb_impl = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);
  ASSERT_NO_FATAL_FAILURE(StartHostSession(usb_impl));

  // 1. One transfer holds a whole WRTE packet with a 512-byte payload, then the header of the next
  // WRTE packet and the first 10 bytes of its 100-byte payload.
  std::vector<uint8_t> transfer = AdbHeader(kAdbWrte, kBulkMaxPacket);
  transfer.resize(transfer.size() + kBulkMaxPacket, 0xab);
  std::vector<uint8_t> next_hdr = AdbHeader(kAdbWrte, 100);
  transfer.insert(transfer.end(), next_hdr.begin(), next_hdr.end());
  transfer.resize(transfer.size() + 10, 0xcd);
  driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, transfer);
  });
  auto rx = usb_impl->Receive();
  ASSERT_TRUE(rx.ok());
  ASSERT_TRUE(rx->is_ok());
  EXPECT_EQ(rx->value()->data.size(), transfer.size());

  // 2. The host adb server is killed, and the new server's CNXN arrives at a packet boundary.
  // Because the client is still waiting for the rest of the second packet, the driver restarts USB.
  handler.expected_statuses_.emplace(0);
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, AdbHeader(kAdbCnxn));
  });
  ExpectHandleOneEventSafe(usb_impl, handler);
  EXPECT_EQ(usb_impl.HandleOneEvent(handler).status(), ZX_ERR_PEER_CLOSED);

  WaitForState(State::kAwaitingUsbConnection);
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_EQ(env.fake_dev_->deconfigure_count(), 1u); });
  EXPECT_TRUE(HasFunctionEvent("host_reconnected: CNXN rx-busy"));

  usb_impl = {};
  SafeStopDriver();
}

// The host adb server is killed after sending its first CNXN's header but before its banner, so the
// client is waiting for the banner when the new server's CNXN arrives. The device hasn't sent
// anything yet, but the client holds part of a packet, so the driver restarts USB.
TEST_F(UsbAdbTest, CnxnWhileFirstCnxnIsIncompleteRestartsUsb) {
  auto usb_impl = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, AdbHeader(kAdbCnxn, 32));
  });
  auto rx = usb_impl->Receive();
  ASSERT_TRUE(rx.ok());
  ASSERT_TRUE(rx->is_ok());
  EXPECT_EQ(rx->value()->data.size(), kAdbHeaderSize);

  handler.expected_statuses_.emplace(0);
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, AdbHeader(kAdbCnxn));
  });
  ExpectHandleOneEventSafe(usb_impl, handler);
  EXPECT_EQ(usb_impl.HandleOneEvent(handler).status(), ZX_ERR_PEER_CLOSED);

  WaitForState(State::kAwaitingUsbConnection);
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_EQ(env.fake_dev_->deconfigure_count(), 1u); });
  EXPECT_TRUE(HasFunctionEvent("host_reconnected: CNXN rx-busy"));

  usb_impl = {};
  SafeStopDriver();
}

TEST_F(UsbAdbTest, CnxnNotInItsOwnPacketIsDelivered) {
  auto usb_impl = NormalStartAdb();
  ASSERT_NO_FATAL_FAILURE(StartHostSession(usb_impl));

  // A CNXN header that does not start on a packet boundary, or that is followed by more data, was
  // not sent as its own packet, so it is payload and is passed to the client.
  std::vector<uint8_t> unaligned = AfterStaleData(100, AdbHeader(kAdbCnxn));
  std::vector<uint8_t> leading = AdbHeader(kAdbCnxn);
  leading.resize(kBulkMaxPacket + 100, 0xab);
  for (const auto& data : {unaligned, leading}) {
    driver_test_.RunInEnvironmentTypeContext([&data](UsbAdbEnvironment& env) {
      env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, data);
    });
    auto result = usb_impl->Receive();
    ASSERT_TRUE(result.ok());
    ASSERT_TRUE(result->is_ok());
    EXPECT_EQ(result->value()->data.size(), data.size());
  }

  driver_test_.RunInDriverContext(
      [](UsbAdbDevice& dev) { EXPECT_EQ(UsbAdbTestHelper::state(dev), State::kOnline); });
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_EQ(env.fake_dev_->deconfigure_count(), 0u); });

  SafeStopDriver();
}

TEST_F(UsbAdbTest, CnxnBeforeDeviceRepliesIsDelivered) {
  auto usb_impl = NormalStartAdb();

  // Until the device has sent anything, a repeated CNXN does not indicate a stale session and is
  // passed to the client.
  for (int i = 0; i < 2; i++) {
    driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
      env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, AdbHeader(kAdbCnxn));
    });
    auto result = usb_impl->Receive();
    ASSERT_TRUE(result.ok());
    ASSERT_TRUE(result->is_ok());
    EXPECT_EQ(result->value()->data.size(), AdbHeader(kAdbCnxn).size());
  }

  driver_test_.RunInDriverContext(
      [](UsbAdbDevice& dev) { EXPECT_EQ(UsbAdbTestHelper::state(dev), State::kOnline); });
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_EQ(env.fake_dev_->deconfigure_count(), 0u); });

  SafeStopDriver();
}

TEST_F(UsbAdbTest, OtherHeadersDuringHostSessionAreDelivered) {
  auto usb_impl = NormalStartAdb();
  ASSERT_NO_FATAL_FAILURE(StartHostSession(usb_impl));

  // Only CNXN restarts USB; other packet headers are passed to the client.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, AdbHeader(kAdbWrte));
  });
  auto result = usb_impl->Receive();
  ASSERT_TRUE(result.ok());
  ASSERT_TRUE(result->is_ok());
  EXPECT_EQ(result->value()->data.size(), AdbHeader(kAdbWrte).size());

  driver_test_.RunInDriverContext(
      [](UsbAdbDevice& dev) { EXPECT_EQ(UsbAdbTestHelper::state(dev), State::kOnline); });
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_EQ(env.fake_dev_->deconfigure_count(), 0u); });

  SafeStopDriver();
}

TEST_F(UsbAdbTest, OfflineTxDoesNotStartHostSession) {
  auto [client_end, server_end] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  ASSERT_TRUE(client_->StartAdb(std::move(server_end), {}, {}).ok());
  auto usb_impl = fidl::WireClient<fadb::UsbAdbImpl>(
      std::move(client_end), fdf::Dispatcher::GetCurrent()->async_dispatcher());

  // While offline, the client queues more data than fits in the bulk IN request pool, so some of
  // it is still being sent after the endpoints are enabled, from TxComplete(). A FIDL message is
  // limited to 64 KiB, so the data is queued as two writes that together need more requests than
  // the pool has.
  constexpr size_t kChunksPerWrite = kBulkTxCount / 2 + 1;
  constexpr size_t kOfflineWrites = 2;
  static_assert(kChunksPerWrite * kOfflineWrites > kBulkTxCount);
  std::vector<uint8_t> offline_data(kVmoDataSize * kChunksPerWrite, 0xaa);
  std::atomic<size_t> offline_tx_done = 0;
  std::atomic<size_t> offline_tx_ok = 0;
  for (size_t i = 0; i < kOfflineWrites; i++) {
    usb_impl
        ->QueueTx(fidl::VectorView<uint8_t>::FromExternal(offline_data.data(), offline_data.size()))
        .ThenExactlyOnce([&](auto& result) {
          if (result.ok() && result->is_ok()) {
            offline_tx_ok++;
          }
          offline_tx_done++;
        });
  }
  driver_test_.runtime().RunUntil([&]() {
    size_t count = 0;
    driver_test_.RunInDriverContext(
        [&](UsbAdbDevice& dev) { count = UsbAdbTestHelper::TxPendingReqsCount(dev); });
    return count == kOfflineWrites;
  });

  // Bring USB online, and let the host read everything queued while offline.
  WaitConfigured();
  EnableUsb();
  driver_test_.runtime().RunUntil([&]() {
    driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
      auto& bulk_in = env.fake_dev_->fake_endpoint(kBulkInEp);
      while (bulk_in.pending_request_count() > 0) {
        bulk_in.RequestComplete(ZX_OK, kVmoDataSize);
      }
    });
    return offline_tx_done.load() == kOfflineWrites;
  });
  EXPECT_EQ(offline_tx_ok.load(), kOfflineWrites);

  // The host has not sent anything yet, so the data sent so far does not mean that the device has
  // answered a host session. The host's first CNXN is passed to the client rather than treated as a
  // restarted host.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, AdbHeader(kAdbCnxn));
  });
  std::atomic<bool> received = false;
  size_t received_size = 0;
  usb_impl->Receive().ThenExactlyOnce([&](auto& result) {
    if (result.ok() && result->is_ok()) {
      received_size = result->value()->data.size();
    }
    received = true;
  });
  driver_test_.runtime().RunUntil([&]() { return received.load(); });
  EXPECT_EQ(received_size, AdbHeader(kAdbCnxn).size());

  driver_test_.RunInDriverContext(
      [](UsbAdbDevice& dev) { EXPECT_EQ(UsbAdbTestHelper::state(dev), State::kOnline); });
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_EQ(env.fake_dev_->deconfigure_count(), 0u); });

  SafeStopDriver();
}

// A packet header that the client queued while offline is sent once USB is online. The driver still
// knows that the packet is incomplete until the client has queued the rest of its payload.
TEST_F(UsbAdbTest, CnxnWhileOfflineQueuedPacketIsIncompleteRestartsUsb) {
  auto [client_end, server_end] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  ASSERT_TRUE(client_->StartAdb(std::move(server_end), {}, {}).ok());
  auto usb_impl = fidl::WireClient<fadb::UsbAdbImpl>(
      std::move(client_end), fdf::Dispatcher::GetCurrent()->async_dispatcher());

  // 1. While offline, the client queues the header of a WRTE packet with a 100-byte payload.
  std::vector<uint8_t> wrte_hdr = AdbHeader(kAdbWrte, 100);
  std::atomic<bool> hdr_done = false;
  QueueTxAsync(usb_impl, wrte_hdr, &hdr_done);
  driver_test_.runtime().RunUntil([&]() {
    size_t count = 0;
    driver_test_.RunInDriverContext(
        [&](UsbAdbDevice& dev) { count = UsbAdbTestHelper::TxPendingReqsCount(dev); });
    return count == 1u;
  });

  // 2. USB comes online and the header is sent. The host's first CNXN reaches the client.
  WaitConfigured();
  EnableUsb();
  WaitForBulkInPending(1);
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkInEp).RequestComplete(ZX_OK, kAdbHeaderSize);
  });
  driver_test_.runtime().RunUntil([&]() { return hdr_done.load(); });
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, AdbHeader(kAdbCnxn));
  });
  std::atomic<size_t> rx_count = 0;
  std::vector<size_t> rx_sizes;
  ReceiveAsync(usb_impl, 1, &rx_sizes, &rx_count);
  driver_test_.runtime().RunUntil([&]() { return rx_count.load() == 1u; });

  // 3. The client sends 60 of the 100 payload bytes, which starts the host session.
  std::vector<uint8_t> partial_payload(60, 0xab);
  std::atomic<bool> payload_done = false;
  QueueTxAsync(usb_impl, partial_payload, &payload_done);
  WaitForBulkInPending(1);
  driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkInEp).RequestComplete(ZX_OK, partial_payload.size());
  });
  driver_test_.runtime().RunUntil([&]() { return payload_done.load(); });

  // 4. The host adb server is restarted while the packet is incomplete. Bulk IN is idle, but the
  // outgoing packet isn't complete, so the driver restarts USB.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, AdbHeader(kAdbCnxn));
  });
  WaitForState(State::kAwaitingUsbConnection);
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_EQ(env.fake_dev_->deconfigure_count(), 1u); });
  EXPECT_TRUE(HasFunctionEvent("host_reconnected: CNXN tx-busy"));

  usb_impl = {};
  SafeStopDriver();
}

TEST_F(UsbAdbTest, VerifyInspect) {
  auto usb_impl = NormalStartAdb();

  // Queue some tx packets
  ASSERT_NO_FATAL_FAILURE(SendTestData(usb_impl, 100));

  auto dev_client_end = usb_impl.TakeClientEnd();
  fidl::WireClient async_usb(std::move(dev_client_end),
                             fdf::Dispatcher::GetCurrent()->async_dispatcher());

  std::atomic<bool> completed = false;
  size_t actual_size = 0;
  zx_status_t response_status = ZX_ERR_INTERNAL;
  async_usb->Receive().ThenExactlyOnce([&](auto& response) {
    completed = true;
    response_status = response.status();
    if (response.ok()) {
      actual_size = response.value().value()->data.size();
    }
  });

  driver_test_.runtime().RunUntilIdle();

  EXPECT_NO_FATAL_FAILURE(ExpectReceiveData(200));
  driver_test_.runtime().RunUntil([&] { return completed.load(); });
  EXPECT_EQ(response_status, ZX_OK);
  EXPECT_EQ(actual_size, 200u);

  // Fetch inspector from driver
  inspect::Inspector inspector;
  driver_test_.RunInDriverContext([&](UsbAdbDevice& dev) {
    if (auto* tracker = UsbAdbTestHelper::GetThroughputTracker(dev)) {
      tracker->MeasureForTesting(zx::sec(1));
    }
    inspector = UsbAdbTestHelper::GetInspector(dev);
  });

  ASSERT_NO_FATAL_FAILURE(ReadInspect(inspector));

  // Verify adb function inspect node exists
  auto* root_node = this->hierarchy().GetByPath({"usb-adb-function"});
  ASSERT_NE(nullptr, root_node);

  // Verify state string
  const auto* state_prop = root_node->node().get_property<inspect::StringPropertyValue>("state");
  ASSERT_NE(nullptr, state_prop);
  EXPECT_EQ("kOnline", state_prop->value());

  // Verify online boolean property
  const auto* online_prop = root_node->node().get_property<inspect::BoolPropertyValue>("online");
  ASSERT_NE(nullptr, online_prop);
  EXPECT_TRUE(online_prop->value());

  // Verify bulk_in (TX) stats using the shared helper
  auto* bulk_in = this->hierarchy().GetByPath({"usb-adb-function", "bulk_in"});
  ASSERT_NE(nullptr, bulk_in);
  auto err_in =
      usb_inspect::VerifyEndpointInspect(bulk_in, 100, std::nullopt, 0, std::nullopt, 100, 0);
  EXPECT_TRUE(err_in.is_ok()) << err_in.error_value();

  // Verify bulk_out (RX) stats using the shared helper
  auto* bulk_out = this->hierarchy().GetByPath({"usb-adb-function", "bulk_out"});
  ASSERT_NE(nullptr, bulk_out);
  auto err_out =
      usb_inspect::VerifyEndpointInspect(bulk_out, std::nullopt, 200, std::nullopt, 0, 200, 0);
  EXPECT_TRUE(err_out.is_ok()) << err_out.error_value();

  // Verify function-level lifecycle events are logged under usb-adb-function/event_history
  auto* event_history = this->hierarchy().GetByPath({"usb-adb-function", "event_history"});
  ASSERT_NE(nullptr, event_history);
  EXPECT_GT(event_history->children().size(), 0u);

  async_usb = {};
}

TEST_F(UsbAdbTest, QueueTxZeroLengthRejected) {
  // TODO(b/395982869): Move this test to a separate error-expecting test file/suite after all
  // this is done so we don't have to degrade the max_severity checks for other tests.
  auto usb_impl_sync = NormalStartAdb();
  auto dev_client_end = usb_impl_sync.TakeClientEnd();
  fidl::WireClient async_usb(std::move(dev_client_end),
                             fdf::Dispatcher::GetCurrent()->async_dispatcher());

  // Queue a zero-length vector, which should be rejected.
  std::atomic<bool> completed = false;
  async_usb->QueueTx(fidl::VectorView<uint8_t>()).ThenExactlyOnce([&](auto& result) {
    ASSERT_TRUE(result.ok());
    ASSERT_TRUE(result->is_error());
    EXPECT_EQ(result->error_value(), ZX_ERR_INVALID_ARGS);
    completed = true;
  });

  driver_test_.runtime().RunUntil([&]() { return completed.load(); });

  async_usb = {};
}

TEST_F(UsbAdbTest, OfflineRxQueuedAndServicedOnline) {
  auto [client_end, server_end] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  EXPECT_TRUE(client_->StartAdb(std::move(server_end), {}, {}).ok());
  auto usb_impl =
      fidl::WireClient(std::move(client_end), fdf::Dispatcher::GetCurrent()->async_dispatcher());

  constexpr uint32_t kReceiveSize = 128;
  std::atomic<bool> rx_completed = false;
  usb_impl->Receive().ThenExactlyOnce([&](auto& response) {
    ASSERT_TRUE(response.ok());
    ASSERT_TRUE(response.value().is_ok());
    EXPECT_EQ(response.value().value()->data.size(), kReceiveSize);
    rx_completed = true;
  });

  // Wait for the driver to queue the Receive request in its software queue.
  driver_test_.runtime().RunUntil([&]() {
    size_t count = 0;
    driver_test_.RunInDriverContext(
        [&](UsbAdbDevice& dev) { count = UsbAdbTestHelper::RxRequestsCount(dev); });
    return count == 1;
  });

  // Bring USB online.
  WaitConfigured();
  EnableUsb();

  // Trigger RX complete at the hardware layer.
  driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, kReceiveSize);
  });

  // Wait for the background thread to finish.
  driver_test_.runtime().RunUntil([&]() { return rx_completed.load(); });

  usb_impl = {};
}

TEST_F(UsbAdbTest, StartAdbTwiceFails) {
  auto usb_impl = NormalStartAdb();

  // Try to start ADB again with a new channel. It should fail with ZX_ERR_ALREADY_BOUND.
  auto [client_end, server_end] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  auto result = client_->StartAdb(std::move(server_end), {}, {});
  ASSERT_TRUE(result.ok());
  ASSERT_TRUE(result->is_error());
  EXPECT_EQ(result->error_value(), ZX_ERR_ALREADY_BOUND);
}

TEST_F(UsbAdbTest, IsConfiguredReflectsDeconfigureState) {
  auto usb_impl = NormalStartAdb();
  driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
    EXPECT_TRUE(env.fake_dev_->is_configured());
    EXPECT_EQ(env.fake_dev_->deconfigure_count(), 0u);
    EXPECT_TRUE(env.fake_dev_->disabled_endpoints().empty());
  });

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).set_hold_cancel(true);
    env.fake_dev_->fake_endpoint(kBulkInEp).set_hold_cancel(true);
  });

  // Trigger ADB-initiated USB reset via StopAdb().
  auto dev_client_end = client_.TakeClientEnd();
  fidl::WireClient async_client(std::move(dev_client_end),
                                fdf::Dispatcher::GetCurrent()->async_dispatcher());
  std::atomic<bool> stop_done = false;
  async_client->StopAdb().ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.ok());
    stop_done = true;
  });
  WaitForState(State::kStoppingForReconnect);

  // 1. DisableEndpoint should be dispatched upon stop request while CancelAll is still pending:
  driver_test_.runtime().RunUntil([&] {
    size_t disabled_count = 0;
    driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
      disabled_count = env.fake_dev_->disabled_endpoints().size();
    });
    return disabled_count == 2u;
  });

  // 2. Deconfigure() should NOT have been called yet while CancelAll is pending:
  driver_test_.RunInEnvironmentTypeContext(
      [&](UsbAdbEnvironment& env) { EXPECT_EQ(env.fake_dev_->deconfigure_count(), 0u); });
  EXPECT_FALSE(stop_done.load());

  // 3. Release CancelAll:
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).ReleaseCancelAll();
    env.fake_dev_->fake_endpoint(kBulkInEp).ReleaseCancelAll();
    env.fake_dev_->fake_endpoint(kBulkOutEp).set_hold_cancel(false);
    env.fake_dev_->fake_endpoint(kBulkInEp).set_hold_cancel(false);
    env.CancelAllUsbRequests();
  });

  // 4. Now Deconfigure() should have been called and StopAdb() completed:
  driver_test_.runtime().RunUntil([&]() {
    size_t count = 0;
    driver_test_.RunInEnvironmentTypeContext(
        [&](UsbAdbEnvironment& env) { count = env.fake_dev_->deconfigure_count(); });
    return count >= 1 && stop_done.load();
  });
  async_client = {};
}

TEST_F(UsbAdbTest, OfflineTxQueuedAndFlushedOnline) {
  auto [client_end, server_end] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  ASSERT_TRUE(client_->StartAdb(std::move(server_end), {}, {}).ok());
  auto usb_impl = fidl::WireClient<fadb::UsbAdbImpl>(
      std::move(client_end), fdf::Dispatcher::GetCurrent()->async_dispatcher());

  // Queue a TX request while offline.
  std::vector<uint8_t> test_data(100, 0xAA);
  std::atomic<bool> tx_completed = false;
  usb_impl->QueueTx(fidl::VectorView<uint8_t>::FromExternal(test_data.data(), test_data.size()))
      .ThenExactlyOnce([&](fidl::WireUnownedResult<fadb::UsbAdbImpl::QueueTx>& result) {
        if (result.ok() && result->is_ok()) {
          tx_completed = true;
        }
      });

  // Wait for the driver to receive and queue the request in its software queue.
  driver_test_.runtime().RunUntil([&]() {
    size_t count = 0;
    driver_test_.RunInDriverContext(
        [&](UsbAdbDevice& dev) { count = UsbAdbTestHelper::TxPendingReqsCount(dev); });
    return count == 1;
  });

  // Verify that nothing has been queued to the hardware yet.
  driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
    EXPECT_EQ(env.fake_dev_->fake_endpoint(kBulkInEp).pending_request_count(), 0u);
  });

  // Now bring USB online.
  WaitConfigured();
  EnableUsb();

  // The driver should now automatically dequeue the request and queue it to bulk IN endpoint.
  driver_test_.runtime().RunUntil([&]() {
    size_t pending_endpoints = 0;
    driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
      pending_endpoints = env.fake_dev_->fake_endpoint(kBulkInEp).pending_request_count();
    });
    return pending_endpoints == 1;
  });

  // Complete the request at the hardware layer.
  driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkInEp).RequestComplete(ZX_OK, test_data.size());
  });

  // Wait for the FIDL callback to finish.
  driver_test_.runtime().RunUntil([&]() { return tx_completed.load(); });
}

TEST_F(UsbAdbTest, DisconnectTransitionsToStoppingState) {
  auto usb_impl = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  // Disable cancellation so the fake endpoints hold onto the requests during stopping.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).set_hold_cancel(true);
    env.fake_dev_->fake_endpoint(kBulkInEp).set_hold_cancel(true);
  });

  // Deconfiguring USB transitions driver state to kStoppingForReconnect and holds the
  // SetConfigured(false) completer until CancelAll finishes.
  auto iface_client_end = iface_client_.TakeClientEnd();
  fidl::WireClient async_iface(std::move(iface_client_end),
                               fdf::Dispatcher::GetCurrent()->async_dispatcher());
  std::atomic<bool> unconfigured_done = false;
  async_iface->SetConfigured(false, fuchsia_hardware_usb_descriptor::wire::UsbSpeed::kHigh)
      .ThenExactlyOnce([&](auto& result) {
        EXPECT_TRUE(result.ok());
        EXPECT_TRUE(result->is_ok());
        unconfigured_done = true;
      });

  WaitForState(State::kStoppingForReconnect);
  EXPECT_FALSE(unconfigured_done.load());

  // Release cancellation so the driver can finish stopping cleanly.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).ReleaseCancelAll();
    env.fake_dev_->fake_endpoint(kBulkInEp).ReleaseCancelAll();
    env.fake_dev_->fake_endpoint(kBulkOutEp).set_hold_cancel(false);
    env.fake_dev_->fake_endpoint(kBulkInEp).set_hold_cancel(false);
    env.CancelAllUsbRequests();
  });

  driver_test_.runtime().RunUntil([&]() { return unconfigured_done.load(); });
  async_iface = {};

  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, TeardownWhileRequestsPending) {
  auto usb_impl = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  // Disable cancellation so the fake endpoints hold onto the requests.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).set_hold_cancel(true);
    env.fake_dev_->fake_endpoint(kBulkInEp).set_hold_cancel(true);
  });

  // Initiate disconnect/reset while hold is active to set up pending CancelAll requests.
  usb_impl = {};
  iface_client_ = {};

  WaitForState(State::kStoppingForReconnect);

  // Verify the driver is waiting for CancelAll and in stopping state:
  driver_test_.RunInDriverContext([&](UsbAdbDevice& dev) {
    EXPECT_FALSE(UsbAdbTestHelper::CancelAllCompleted(dev));
    EXPECT_EQ(UsbAdbTestHelper::state(dev), State::kStoppingForReconnect);
  });

  // Release cancellation so the driver receives the CancelAll callbacks during unbind.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).ReleaseCancelAll();
    env.fake_dev_->fake_endpoint(kBulkInEp).ReleaseCancelAll();
    env.fake_dev_->fake_endpoint(kBulkOutEp).set_hold_cancel(false);
    env.fake_dev_->fake_endpoint(kBulkInEp).set_hold_cancel(false);
    env.CancelAllUsbRequests();
  });

  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, InspectStateTransitions) {
  inspect::Inspector inspector;
  driver_test_.RunInDriverContext(
      [&](UsbAdbDevice& dev) { inspector = UsbAdbTestHelper::GetInspector(dev); });
  ASSERT_NO_FATAL_FAILURE(ReadInspect(inspector));
  auto* root_node = this->hierarchy().GetByPath({"usb-adb-function"});
  ASSERT_NE(nullptr, root_node);
  const auto* state_prop = root_node->node().get_property<inspect::StringPropertyValue>("state");
  ASSERT_NE(nullptr, state_prop);
  EXPECT_EQ("kAwaitingUsbConnection", state_prop->value());
  const auto* online_prop = root_node->node().get_property<inspect::BoolPropertyValue>("online");
  ASSERT_NE(nullptr, online_prop);
  EXPECT_FALSE(online_prop->value());

  auto usb_impl = NormalStartAdb();
  driver_test_.RunInDriverContext(
      [&](UsbAdbDevice& dev) { inspector = UsbAdbTestHelper::GetInspector(dev); });
  ASSERT_NO_FATAL_FAILURE(ReadInspect(inspector));
  root_node = this->hierarchy().GetByPath({"usb-adb-function"});
  ASSERT_NE(nullptr, root_node);
  state_prop = root_node->node().get_property<inspect::StringPropertyValue>("state");
  ASSERT_NE(nullptr, state_prop);
  EXPECT_EQ("kOnline", state_prop->value());
  online_prop = root_node->node().get_property<inspect::BoolPropertyValue>("online");
  ASSERT_NE(nullptr, online_prop);
  EXPECT_TRUE(online_prop->value());

  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, InspectLifecycleEvents) {
  auto has_function_event = [&](const std::string& expected_event) {
    const auto* event_history = this->hierarchy().GetByPath({"usb-adb-function", "event_history"});
    if (event_history == nullptr) {
      return false;
    }
    for (const auto& child : event_history->children()) {
      const auto* time_prop = child.node().get_property<inspect::UintPropertyValue>("@time");
      const auto* event_prop = child.node().get_property<inspect::StringPropertyValue>("event");
      if (time_prop != nullptr && event_prop != nullptr && event_prop->value() == expected_event) {
        return true;
      }
    }
    return false;
  };

  auto has_endpoint_event = [&](const char* endpoint_name, const std::string& expected_event) {
    const auto* event_history =
        this->hierarchy().GetByPath({"usb-adb-function", endpoint_name, "event_history"});
    if (event_history == nullptr) {
      return false;
    }
    for (const auto& child : event_history->children()) {
      const auto* time_prop = child.node().get_property<inspect::UintPropertyValue>("@time");
      const auto* event_prop = child.node().get_property<inspect::StringPropertyValue>("event");
      if (time_prop != nullptr && event_prop != nullptr && event_prop->value() == expected_event) {
        return true;
      }
    }
    return false;
  };

  auto expect_lifecycle_event = [&](const std::string& expected_event) {
    inspect::Inspector inspector;
    driver_test_.RunInDriverContext(
        [&](UsbAdbDevice& dev) { inspector = UsbAdbTestHelper::GetInspector(dev); });
    ASSERT_NO_FATAL_FAILURE(ReadInspect(inspector));
    EXPECT_TRUE(has_function_event(expected_event))
        << "Missing event '" << expected_event << "' in usb-adb-function/event_history";
    EXPECT_FALSE(has_endpoint_event("bulk_in", expected_event))
        << "Function event '" << expected_event << "' unexpectedly duplicated in bulk_in";
    EXPECT_FALSE(has_endpoint_event("bulk_out", expected_event))
        << "Function event '" << expected_event << "' unexpectedly duplicated in bulk_out";
  };

  // 1. StartAdb logs "adb_client_connected" and configuring USB logs "SetConfigured(true)".
  auto usb_impl = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);
  ASSERT_NO_FATAL_FAILURE(expect_lifecycle_event("adb_client_connected"));
  ASSERT_NO_FATAL_FAILURE(expect_lifecycle_event("SetConfigured(true)"));

  // 2. SetConfigured(false) while kOnline logs unconfigure milestones on the function node
  // and per-endpoint "CancelAll complete" on bulk_in and bulk_out.
  auto deconfig_result = iface_client_->SetConfigured({{
      .configured = false,
      .speed = fuchsia_hardware_usb_descriptor::UsbSpeed::kHigh,
  }});
  ASSERT_TRUE(deconfig_result.is_ok());
  WaitForState(State::kAwaitingUsbConnection);
  ASSERT_NO_FATAL_FAILURE(expect_lifecycle_event("usb_bus_disconnected: SetConfigured(false)"));
  ASSERT_NO_FATAL_FAILURE(expect_lifecycle_event("SetConfigured(false) start"));
  ASSERT_NO_FATAL_FAILURE(expect_lifecycle_event("DisableEndpoints complete"));
  ASSERT_NO_FATAL_FAILURE(expect_lifecycle_event("SetConfigured(false) reply"));
  EXPECT_TRUE(has_endpoint_event("bulk_in", "CancelAll complete"));
  EXPECT_TRUE(has_endpoint_event("bulk_out", "CancelAll complete"));

  {
    inspect::Inspector inspector;
    driver_test_.RunInDriverContext(
        [&](UsbAdbDevice& dev) { inspector = UsbAdbTestHelper::GetInspector(dev); });
    ASSERT_NO_FATAL_FAILURE(ReadInspect(inspector));
    const auto* adb_node = hierarchy_->GetByPath({"usb-adb-function"});
    ASSERT_NE(adb_node, nullptr);
    const auto* cfg_prop = adb_node->node().get_property<inspect::BoolPropertyValue>("configured");
    ASSERT_NE(cfg_prop, nullptr);
    EXPECT_FALSE(cfg_prop->value());
    const auto* uncfg_prop =
        adb_node->node().get_property<inspect::BoolPropertyValue>("unconfiguring");
    ASSERT_NE(uncfg_prop, nullptr);
    EXPECT_FALSE(uncfg_prop->value());
    const auto* true_cnt =
        adb_node->node().get_property<inspect::UintPropertyValue>("set_configured_true_count");
    ASSERT_NE(true_cnt, nullptr);
    EXPECT_EQ(true_cnt->value(), 1u);
    const auto* false_cnt =
        adb_node->node().get_property<inspect::UintPropertyValue>("set_configured_false_count");
    ASSERT_NE(false_cnt, nullptr);
    EXPECT_EQ(false_cnt->value(), 1u);

    for (const char* ep_name : {"bulk_in", "bulk_out"}) {
      const auto* ep_node = hierarchy_->GetByPath({"usb-adb-function", ep_name});
      ASSERT_NE(ep_node, nullptr) << ep_name;
      const auto* canc = ep_node->node().get_property<inspect::BoolPropertyValue>("cancelled");
      ASSERT_NE(canc, nullptr) << ep_name;
      EXPECT_TRUE(canc->value());
      const auto* inflight =
          ep_node->node().get_property<inspect::UintPropertyValue>("in_flight_requests");
      ASSERT_NE(inflight, nullptr) << ep_name;
      EXPECT_EQ(inflight->value(), 0u);
      const auto* total =
          ep_node->node().get_property<inspect::UintPropertyValue>("total_requests");
      ASSERT_NE(total, nullptr) << ep_name;
      EXPECT_GT(total->value(), 0u);
    }
  }

  // 3. StopAdb while kOnline logs both "adb_client_disconnected: StopAdb" and "reset_usb_on_stop".
  // SetConfigured(false) in step 2 keeps both usb_function_binding_ and adb_binding_ bound,
  // so drain the offline status event and re-enable USB on the existing bindings.
  handler.expected_statuses_.emplace(fadb::StatusFlags(0));
  ExpectHandleOneEventSafe(usb_impl, handler);
  EnableUsb();
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  // Hold CancelAll briefly so we also exercise connecting a new ADB client while stopping for
  // reconnect ("adb_client_connected_during_stop").
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).set_hold_cancel(true);
    env.fake_dev_->fake_endpoint(kBulkInEp).set_hold_cancel(true);
  });

  std::atomic<bool> stop_done = false;
  auto dev_client_end = client_.TakeClientEnd();
  fidl::WireClient async_client(std::move(dev_client_end),
                                fdf::Dispatcher::GetCurrent()->async_dispatcher());
  async_client->StopAdb().ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.ok());
    stop_done = true;
  });
  WaitForState(State::kStoppingForReconnect);
  ASSERT_NO_FATAL_FAILURE(expect_lifecycle_event("adb_client_disconnected: StopAdb"));
  ASSERT_NO_FATAL_FAILURE(expect_lifecycle_event("reset_usb_on_stop"));

  auto [client_end_during_stop, server_end_during_stop] =
      fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  std::atomic<bool> start_during_stop_done = false;
  async_client->StartAdb(std::move(server_end_during_stop), {}, {})
      .ThenExactlyOnce([&](auto& result) {
        auto done = fit::defer([&] { start_during_stop_done = true; });
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          EXPECT_TRUE(result->is_ok());
        }
      });
  driver_test_.runtime().RunUntil([&] {
    inspect::Inspector inspector;
    driver_test_.RunInDriverContext(
        [&](UsbAdbDevice& dev) { inspector = UsbAdbTestHelper::GetInspector(dev); });
    ReadInspect(inspector);
    return has_function_event("adb_client_connected_during_stop");
  });
  ASSERT_NO_FATAL_FAILURE(expect_lifecycle_event("adb_client_connected_during_stop"));
  EXPECT_FALSE(start_during_stop_done.load());

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).ReleaseCancelAll();
    env.fake_dev_->fake_endpoint(kBulkInEp).ReleaseCancelAll();
    env.fake_dev_->fake_endpoint(kBulkOutEp).set_hold_cancel(false);
    env.fake_dev_->fake_endpoint(kBulkInEp).set_hold_cancel(false);
    env.CancelAllUsbRequests();
  });
  driver_test_.runtime().RunUntil(
      [&] { return stop_done.load() && start_during_stop_done.load(); });
  WaitForState(State::kAwaitingUsbConnection);
  async_client = {};
  client_.Bind(*driver_test_.Connect<fadb::Service::Adb>());
  client_end_during_stop.reset();
  driver_test_.runtime().RunUntil([&]() {
    bool bound = true;
    driver_test_.RunInDriverContext(
        [&](UsbAdbDevice& dev) { bound = UsbAdbTestHelper::has_adb_binding(dev); });
    return !bound;
  });

  // 4. RxComplete / TxComplete observing ZX_ERR_IO_NOT_PRESENT while kOnline logs
  // "usb_disconnect_observed: RxComplete" / "usb_disconnect_observed: TxComplete", and
  // closing UsbAdbImpl when configure subsequently fails logs "restarting_usb_connection_failed".
  iface_client_ = {};
  usb_impl = NormalStartAdb();
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_ERR_IO_NOT_PRESENT, 0);
  });
  driver_test_.runtime().RunUntil([&]() {
    inspect::Inspector inspector;
    driver_test_.RunInDriverContext(
        [&](UsbAdbDevice& dev) { inspector = UsbAdbTestHelper::GetInspector(dev); });
    ReadInspect(inspector);
    return has_function_event("usb_disconnect_observed: RxComplete");
  });

  // Reset usb_disconnect_observed_ via SetConfigured(false) -> SetConfigured(true), then queue a TX
  // packet and fail it with ZX_ERR_IO_NOT_PRESENT to verify "usb_disconnect_observed: TxComplete".
  ASSERT_TRUE(iface_client_
                  ->SetConfigured({{
                      .configured = false,
                      .speed = fuchsia_hardware_usb_descriptor::UsbSpeed::kHigh,
                  }})
                  .is_ok());
  WaitForState(State::kAwaitingUsbConnection);
  handler.expected_statuses_.emplace(fadb::StatusFlags(0));
  ExpectHandleOneEventSafe(usb_impl, handler);

  EnableUsb();
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  uint8_t tx_byte = 0x55;
  auto async_usb = fidl::WireClient<fadb::UsbAdbImpl>(
      usb_impl.TakeClientEnd(), fdf::Dispatcher::GetCurrent()->async_dispatcher());
  async_usb->QueueTx(fidl::VectorView<uint8_t>::FromExternal(&tx_byte, 1))
      .ThenExactlyOnce([](auto&) {});
  driver_test_.runtime().RunUntil([&]() {
    size_t pending = 0;
    driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
      pending = env.fake_dev_->fake_endpoint(kBulkInEp).pending_request_count();
    });
    return pending == 1u;
  });
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkInEp).RequestComplete(ZX_ERR_IO_NOT_PRESENT, 0);
  });
  driver_test_.runtime().RunUntil([&]() {
    inspect::Inspector inspector;
    driver_test_.RunInDriverContext(
        [&](UsbAdbDevice& dev) { inspector = UsbAdbTestHelper::GetInspector(dev); });
    ReadInspect(inspector);
    return has_function_event("usb_disconnect_observed: TxComplete");
  });

  // Re-cycle SetConfigured(false)/(true) so usb_disconnect_observed_ is false, close
  // iface_client_ while bound to verify "usb_function_disconnected: unbind", inject Configure
  // failure, and close async_usb to verify "adb_client_disconnected: unbind" +
  // "restarting_usb_connection_failed".
  ASSERT_TRUE(iface_client_
                  ->SetConfigured({{
                      .configured = false,
                      .speed = fuchsia_hardware_usb_descriptor::UsbSpeed::kHigh,
                  }})
                  .is_ok());
  WaitForState(State::kAwaitingUsbConnection);
  EnableUsb();
  iface_client_ = {};
  driver_test_.runtime().RunUntil([&]() {
    inspect::Inspector inspector;
    driver_test_.RunInDriverContext(
        [&](UsbAdbDevice& dev) { inspector = UsbAdbTestHelper::GetInspector(dev); });
    ReadInspect(inspector);
    return has_function_event("usb_function_disconnected: unbind");
  });

  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->set_configure_status(ZX_ERR_BAD_STATE); });

  async_usb = {};
  WaitForState(State::kAwaitingUsbConnection);
  ASSERT_NO_FATAL_FAILURE(expect_lifecycle_event("adb_client_disconnected: unbind"));
  ASSERT_NO_FATAL_FAILURE(expect_lifecycle_event("restarting_usb_connection_failed"));

  // 5. Stopping the driver logs "driver_stopped".
  inspect::Inspector inspector;
  driver_test_.RunInDriverContext(
      [&](UsbAdbDevice& dev) { inspector = UsbAdbTestHelper::GetInspector(dev); });
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
  ASSERT_NO_FATAL_FAILURE(ReadInspect(inspector));
  EXPECT_TRUE(has_function_event("driver_stopped"));
}

TEST_F(UsbAdbTest, StartAdbFailsWhileStopping) {
  driver_test_.RunInDriverContext(
      [](UsbAdbDevice& dev) { UsbAdbTestHelper::set_state(dev, State::kStoppingForUnbind); });

  auto [client_end, server_end] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  auto result = client_->StartAdb(std::move(server_end), {}, {});
  EXPECT_TRUE(result.ok());
  EXPECT_TRUE(result->is_error());
  EXPECT_EQ(result->error_value(), ZX_ERR_BAD_STATE);

  driver_test_.RunInDriverContext(
      [](UsbAdbDevice& dev) { UsbAdbTestHelper::set_state(dev, State::kAwaitingUsbConnection); });
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, OperationsFailWhileStopping) {
  auto [client_end, server_end] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  auto result = client_->StartAdb(std::move(server_end), {}, {});
  EXPECT_TRUE(result.ok());

  fidl::WireSyncClient<fadb::UsbAdbImpl> adb_client{std::move(client_end)};

  driver_test_.RunInDriverContext(
      [](UsbAdbDevice& dev) { UsbAdbTestHelper::set_state(dev, State::kStoppingForUnbind); });

  std::vector<uint8_t> data(1);
  auto tx_result =
      adb_client->QueueTx(fidl::VectorView<uint8_t>::FromExternal(data.data(), data.size()));
  EXPECT_TRUE(tx_result.ok());
  EXPECT_TRUE(tx_result->is_error());
  EXPECT_EQ(tx_result->error_value(), ZX_ERR_BAD_STATE);

  auto rx_result = adb_client->Receive();
  EXPECT_TRUE(rx_result.ok());
  EXPECT_TRUE(rx_result->is_error());
  EXPECT_EQ(rx_result->error_value(), ZX_ERR_BAD_STATE);

  driver_test_.RunInDriverContext(
      [](UsbAdbDevice& dev) { UsbAdbTestHelper::set_state(dev, State::kAwaitingUsbConnection); });
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, EarlyConnectRace) {
  auto [client_end, server_end] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  EXPECT_TRUE(client_->StartAdb(std::move(server_end), {}, {}).ok());

  uint8_t test_data[] = {0x01, 0x02, 0x03};

  fidl::WireClient async_usb(std::move(client_end),
                             fdf::Dispatcher::GetCurrent()->async_dispatcher());

  bool completed = false;
  async_usb->QueueTx(fidl::VectorView<uint8_t>::FromExternal(test_data, sizeof(test_data)))
      .ThenExactlyOnce([&](auto& response) { completed = true; });

  driver_test_.runtime().RunUntil([&]() {
    size_t count = 0;
    driver_test_.RunInDriverContext(
        [&](UsbAdbDevice& dev) { count = UsbAdbTestHelper::TxPendingReqsCount(dev); });
    return count == 1;
  });

  SafeStopDriver();
}

TEST_F(UsbAdbTest, ReconnectHandlesConfigureFailureGracefully) {
  auto usb_impl = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);
  // Set the fake device to reject subsequent Configure calls (simulating peripheral
  // stopping/tearing down).
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->set_configure_status(ZX_ERR_BAD_STATE); });

  // Trigger an ADB-initiated USB reset by closing the UsbAdbImpl channel while online.
  usb_impl = {};
  WaitForState(State::kAwaitingUsbConnection);

  // The driver should have attempted to restart USB, encountered ZX_ERR_BAD_STATE,
  // transitioned cleanly to kAwaitingUsbConnection, and logged a warning without panicking.
  // Verify that subsequent StopAdb() completes cleanly (returning zx::ok()) rather than hanging.
  auto stop_res = client_->StopAdb();
  ASSERT_TRUE(stop_res.ok());
  EXPECT_TRUE(stop_res->is_ok());

  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

// Verifies that SetConfigured(false) from usb-peripheral (e.g. on physical unplug or host reset)
// holds its FIDL completer until CancelAll() finishes, does NOT call function_->Deconfigure()
// or StartUsb(), and keeps both usb_function_binding_ and adb_binding_ alive across reconnect.
TEST_F(UsbAdbTest, SetConfiguredFalseDoesNotDeconfigureFunctionAndKeepsAdbBound) {
  auto usb_impl = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).set_hold_cancel(true);
    env.fake_dev_->fake_endpoint(kBulkInEp).set_hold_cancel(true);
  });

  auto iface_client_end = iface_client_.TakeClientEnd();
  fidl::WireClient async_iface(std::move(iface_client_end),
                               fdf::Dispatcher::GetCurrent()->async_dispatcher());

  std::atomic<bool> set_configured_done = false;
  async_iface->SetConfigured(false, fuchsia_hardware_usb_descriptor::wire::UsbSpeed::kHigh)
      .ThenExactlyOnce([&](auto& result) {
        ASSERT_TRUE(result.ok());
        EXPECT_TRUE(result->is_ok());
        set_configured_done = true;
      });

  WaitForState(State::kStoppingForReconnect);
  EXPECT_FALSE(set_configured_done.load());

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).ReleaseCancelAll();
    env.fake_dev_->fake_endpoint(kBulkInEp).ReleaseCancelAll();
    env.fake_dev_->fake_endpoint(kBulkOutEp).set_hold_cancel(false);
    env.fake_dev_->fake_endpoint(kBulkInEp).set_hold_cancel(false);
    env.CancelAllUsbRequests();
  });

  driver_test_.runtime().RunUntil([&]() { return set_configured_done.load(); });
  WaitForState(State::kAwaitingUsbConnection);

  // Verify Deconfigure() was NEVER called and both bindings remain alive.
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_EQ(env.fake_dev_->deconfigure_count(), 0u); });
  driver_test_.RunInDriverContext([](UsbAdbDevice& dev) {
    EXPECT_TRUE(UsbAdbTestHelper::has_usb_function_binding(dev));
    EXPECT_TRUE(UsbAdbTestHelper::has_adb_binding(dev));
  });

  // The existing usb_impl client must receive OnStatusChanged(0) without its channel closing.
  handler.expected_statuses_.emplace(fadb::StatusFlags(0));
  ExpectHandleOneEventSafe(usb_impl, handler);

  // Re-configuring on the same async_iface brings the same usb_impl client back online.
  std::atomic<bool> reconfigured_done = false;
  async_iface->SetConfigured(true, fuchsia_hardware_usb_descriptor::wire::UsbSpeed::kHigh)
      .ThenExactlyOnce([&](auto& result) {
        ASSERT_TRUE(result.ok());
        EXPECT_TRUE(result->is_ok());
        reconfigured_done = true;
      });
  driver_test_.runtime().RunUntil([&]() { return reconfigured_done.load(); });
  WaitForState(State::kOnline);

  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  async_iface = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

// Verifies the physical unplug race: when DWC3 cancels an active RX request with
// ZX_ERR_IO_NOT_PRESENT slightly before usb-peripheral delivers SetConfigured(false),
// ReceiveQueued() does not re-queue the failed request onto the disconnecting endpoint,
// and if adbd calls StopAdb() before SetConfigured(false) arrives, SetConfigured(false)
// coalesces cleanly without logging a warning or calling function_->Deconfigure().
TEST_F(UsbAdbTest, SetConfiguredFalseDuringStopAdbCoalescesWithoutDeconfigure) {
  auto usb_impl_sync = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl_sync, handler);

  auto usb_impl = fidl::WireClient<fadb::UsbAdbImpl>(
      usb_impl_sync.TakeClientEnd(), fdf::Dispatcher::GetCurrent()->async_dispatcher());

  // 1. Queue a Receive() call and complete one bulk OUT request with ZX_ERR_IO_NOT_PRESENT.
  std::atomic<bool> rx_failed = false;
  usb_impl->Receive().ThenExactlyOnce([&](auto& response) {
    ASSERT_TRUE(response.ok());
    ASSERT_TRUE(response->is_error());
    EXPECT_EQ(response->error_value(), ZX_ERR_CANCELED);
    rx_failed = true;
  });

  driver_test_.runtime().RunUntil([&]() {
    size_t count = 0;
    driver_test_.RunInDriverContext(
        [&](UsbAdbDevice& dev) { count = UsbAdbTestHelper::RxRequestsCount(dev); });
    return count == 1;
  });

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_ERR_IO_NOT_PRESENT, 0);
  });

  driver_test_.runtime().RunUntil([&]() { return rx_failed.load(); });

  // ReceiveQueued() must have returned the request to the pool rather than re-queuing it onto the
  // disconnecting endpoint.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    EXPECT_EQ(env.fake_dev_->fake_endpoint(kBulkOutEp).pending_request_count(), kBulkRxCount - 1);
  });

  // 2. Hold CancelAll and simulate adbd calling StopAdb() 5ms before SetConfigured(false) arrives.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).set_hold_cancel(true);
    env.fake_dev_->fake_endpoint(kBulkInEp).set_hold_cancel(true);
  });

  auto dev_client_end = client_.TakeClientEnd();
  fidl::WireClient async_client(std::move(dev_client_end),
                                fdf::Dispatcher::GetCurrent()->async_dispatcher());
  std::atomic<bool> stop_adb_done = false;
  async_client->StopAdb().ThenExactlyOnce([&](auto& result) {
    ASSERT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
    stop_adb_done = true;
  });

  WaitForState(State::kStoppingForReconnect);
  EXPECT_FALSE(stop_adb_done.load());

  // 3. Now SetConfigured(false) arrives from usb-peripheral while kStoppingForReconnect is active.
  auto iface_client_end = iface_client_.TakeClientEnd();
  fidl::WireClient async_iface(std::move(iface_client_end),
                               fdf::Dispatcher::GetCurrent()->async_dispatcher());
  std::atomic<bool> set_configured_done = false;
  async_iface->SetConfigured(false, fuchsia_hardware_usb_descriptor::wire::UsbSpeed::kHigh)
      .ThenExactlyOnce([&](auto& result) {
        ASSERT_TRUE(result.ok());
        EXPECT_TRUE(result->is_ok());
        set_configured_done = true;
      });

  driver_test_.runtime().RunUntilIdle();
  EXPECT_FALSE(stop_adb_done.load());
  EXPECT_FALSE(set_configured_done.load());

  // 4. Release CancelAll and verify both completers finish without calling Deconfigure().
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).ReleaseCancelAll();
    env.fake_dev_->fake_endpoint(kBulkInEp).ReleaseCancelAll();
    env.fake_dev_->fake_endpoint(kBulkOutEp).set_hold_cancel(false);
    env.fake_dev_->fake_endpoint(kBulkInEp).set_hold_cancel(false);
    env.CancelAllUsbRequests();
  });

  driver_test_.runtime().RunUntil(
      [&]() { return stop_adb_done.load() && set_configured_done.load(); });
  WaitForState(State::kAwaitingUsbConnection);

  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_EQ(env.fake_dev_->deconfigure_count(), 0u); });

  usb_impl = {};
  async_client = {};
  async_iface = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

// Verifies that StartAdb() can be called after USB is already online (State::kOnline) AND
// while a previous session's stop/reconnect is still draining (State::kStoppingForReconnect).
TEST_F(UsbAdbTest, StartAdbAfterUsbAlreadyOnlineAndDuringStop) {
  // Part A: Bring USB online BEFORE calling StartAdb(), and verify that a Bulk OUT packet
  // arriving before StartAdb() is buffered in pending_replies_ and delivered once StartAdb()
  // and Receive() are called.
  WaitConfigured();
  EnableUsb();
  WaitForState(State::kOnline);
  ExpectReceiveData(32);

  auto [client_end1, server_end1] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  auto start_res1 = client_->StartAdb(std::move(server_end1), {}, {});
  ASSERT_TRUE(start_res1.ok());
  ASSERT_TRUE(start_res1->is_ok());

  fidl::WireSyncClient<fadb::UsbAdbImpl> usb_impl1(std::move(client_end1));
  EventHandler handler1;
  handler1.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl1, handler1);

  auto rx1_res = usb_impl1->Receive();
  ASSERT_TRUE(rx1_res.ok());
  ASSERT_TRUE(rx1_res->is_ok());
  EXPECT_EQ(rx1_res->value()->data.size(), 32u);

  // Part B: Hold CancelAll, call StopAdb(), and immediately call StartAdb() with a new channel
  // while the driver is still in State::kStoppingForReconnect.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).set_hold_cancel(true);
    env.fake_dev_->fake_endpoint(kBulkInEp).set_hold_cancel(true);
  });

  auto dev_client_end = client_.TakeClientEnd();
  fidl::WireClient async_client(std::move(dev_client_end),
                                fdf::Dispatcher::GetCurrent()->async_dispatcher());
  std::atomic<bool> stop_done = false;
  async_client->StopAdb().ThenExactlyOnce([&](auto& result) {
    auto done = fit::defer([&] { stop_done = true; });
    EXPECT_TRUE(result.ok());
    if (result.ok()) {
      EXPECT_TRUE(result->is_ok());
    }
  });

  WaitForState(State::kStoppingForReconnect);
  handler1.expected_statuses_.emplace(fadb::StatusFlags(0));
  ExpectHandleOneEventSafe(usb_impl1, handler1);
  usb_impl1 = {};

  // Connect new ADB session while State::kStoppingForReconnect is still draining.
  auto [client_end2, server_end2] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  std::atomic<bool> start2_done = false;
  async_client->StartAdb(std::move(server_end2), {}, {}).ThenExactlyOnce([&](auto& result) {
    auto done = fit::defer([&] { start2_done = true; });
    EXPECT_TRUE(result.ok());
    if (result.ok()) {
      EXPECT_TRUE(result->is_ok());
    }
  });
  WaitForPendingStartAdb();
  EXPECT_FALSE(start2_done.load());

  // Pipelined Receive() on the new session channel before StartAdb completes.
  fidl::WireClient<fadb::UsbAdbImpl> usb_impl2(std::move(client_end2),
                                               fdf::Dispatcher::GetCurrent()->async_dispatcher());
  std::atomic<bool> rx2_done = false;
  usb_impl2->Receive().ThenExactlyOnce([&](auto& response) {
    ASSERT_TRUE(response.ok());
    ASSERT_TRUE(response->is_ok());
    EXPECT_EQ(response->value()->data.size(), 64u);
    rx2_done = true;
  });
  driver_test_.runtime().RunUntilIdle();

  // Release CancelAll so the stop completes, restarts USB (Deconfigure -> Configure), and finishes
  // the queued StartAdb() request.
  iface_client_ = {};
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).ReleaseCancelAll();
    env.fake_dev_->fake_endpoint(kBulkInEp).ReleaseCancelAll();
    env.fake_dev_->fake_endpoint(kBulkOutEp).set_hold_cancel(false);
    env.fake_dev_->fake_endpoint(kBulkInEp).set_hold_cancel(false);
    env.CancelAllUsbRequests();
  });

  driver_test_.runtime().RunUntil([&] { return stop_done.load() && start2_done.load(); });
  WaitForState(State::kAwaitingUsbConnection);

  // Re-enable USB and verify the new ADB session comes online and services its queued Receive().
  WaitConfigured();
  EnableUsb();
  ExpectReceiveData(64);
  driver_test_.runtime().RunUntil([&]() { return rx2_done.load(); });

  usb_impl2 = {};
  async_client = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, QueueTxCompletesOnHardwareTxComplete) {
  auto usb_impl = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  auto async_usb_impl = fidl::WireClient<fadb::UsbAdbImpl>(
      usb_impl.TakeClientEnd(), fdf::Dispatcher::GetCurrent()->async_dispatcher());

  // Queue a payload without pre-queuing a completion on the fake Bulk IN endpoint.
  // SendQueued() submits the request to kBulkInEp, while the QueueTx FIDL completer remains
  // pending until TxComplete() receives the hardware completion.
  std::vector<uint8_t> payload = {'r', 'e', 's', 't', 'a', 'r', 't', 'i', 'n', 'g'};
  std::atomic<bool> tx_completed = false;
  async_usb_impl->QueueTx(fidl::VectorView<uint8_t>::FromExternal(payload.data(), payload.size()))
      .ThenExactlyOnce([&tx_completed](auto& result) {
        ASSERT_TRUE(result.ok());
        EXPECT_TRUE(result->is_ok());
        tx_completed = true;
      });

  driver_test_.runtime().RunUntil([&] {
    size_t pending = 0;
    driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
      pending = env.fake_dev_->fake_endpoint(kBulkInEp).pending_request_count();
    });
    return pending == 1u;
  });

  driver_test_.runtime().RunUntilIdle();
  EXPECT_FALSE(tx_completed.load());

  // Complete the in-flight Bulk IN request on the endpoint and verify QueueTx completes.
  driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkInEp).RequestComplete(ZX_OK, payload.size());
  });

  driver_test_.runtime().RunUntil([&] { return tx_completed.load(); });

  async_usb_impl = {};
  SafeStopDriver();
}

TEST_F(UsbAdbTest, QueueTxPipelinedFifoAndErrorCompletion) {
  auto usb_impl = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  auto async_usb_impl = fidl::WireClient<fadb::UsbAdbImpl>(
      usb_impl.TakeClientEnd(), fdf::Dispatcher::GetCurrent()->async_dispatcher());

  std::vector<uint8_t> payload1 = {1, 2, 3, 4};
  std::vector<uint8_t> payload2 = {5, 6, 7, 8};
  std::atomic<bool> tx1_ok = false;
  std::atomic<bool> tx2_failed = false;

  async_usb_impl->QueueTx(fidl::VectorView<uint8_t>::FromExternal(payload1.data(), payload1.size()))
      .ThenExactlyOnce([&tx1_ok](auto& result) {
        ASSERT_TRUE(result.ok());
        EXPECT_TRUE(result->is_ok());
        tx1_ok = true;
      });
  async_usb_impl->QueueTx(fidl::VectorView<uint8_t>::FromExternal(payload2.data(), payload2.size()))
      .ThenExactlyOnce([&tx2_failed](auto& result) {
        ASSERT_TRUE(result.ok());
        EXPECT_TRUE(result->is_error());
        tx2_failed = true;
      });

  driver_test_.runtime().RunUntil([&] {
    size_t pending = 0;
    driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
      pending = env.fake_dev_->fake_endpoint(kBulkInEp).pending_request_count();
    });
    return pending == 2u;
  });

  driver_test_.runtime().RunUntilIdle();
  EXPECT_FALSE(tx1_ok.load());
  EXPECT_FALSE(tx2_failed.load());

  // Complete first Bulk IN request -> only tx1 resolves; tx2 remains pending.
  driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkInEp).RequestComplete(ZX_OK, payload1.size());
  });
  driver_test_.runtime().RunUntil([&] { return tx1_ok.load(); });
  driver_test_.runtime().RunUntilIdle();
  EXPECT_FALSE(tx2_failed.load());

  // Complete second Bulk IN request with hardware error -> tx2 resolves with error.
  driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkInEp).RequestComplete(ZX_ERR_IO_NOT_PRESENT, 0);
  });
  driver_test_.runtime().RunUntil([&] { return tx2_failed.load(); });

  async_usb_impl = {};
  SafeStopDriver();
}

TEST_F(UsbAdbTest, QueueTxOutOfOrderCompletionMatchesByVmoId) {
  auto usb_impl = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  auto async_usb_impl = fidl::WireClient<fadb::UsbAdbImpl>(
      usb_impl.TakeClientEnd(), fdf::Dispatcher::GetCurrent()->async_dispatcher());

  std::vector<uint8_t> payload1 = {1, 2, 3, 4};
  std::vector<uint8_t> payload2 = {5, 6, 7, 8};
  std::atomic<bool> tx1_ok = false;
  std::atomic<bool> tx2_ok = false;

  async_usb_impl->QueueTx(fidl::VectorView<uint8_t>::FromExternal(payload1.data(), payload1.size()))
      .ThenExactlyOnce([&tx1_ok](auto& result) {
        ASSERT_TRUE(result.ok());
        EXPECT_TRUE(result->is_ok());
        tx1_ok = true;
      });
  async_usb_impl->QueueTx(fidl::VectorView<uint8_t>::FromExternal(payload2.data(), payload2.size()))
      .ThenExactlyOnce([&tx2_ok](auto& result) {
        ASSERT_TRUE(result.ok());
        EXPECT_TRUE(result->is_ok());
        tx2_ok = true;
      });

  driver_test_.runtime().RunUntil([&] {
    size_t pending = 0;
    driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
      pending = env.fake_dev_->fake_endpoint(kBulkInEp).pending_request_count();
    });
    return pending == 2u;
  });

  // Complete the second request (index 1) out of order before the first request (index 0).
  // Matching by VMO ID must resolve tx2 while keeping tx1 pending until its own request completes.
  driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkInEp).RequestCompleteAtIndex(1, ZX_OK, payload2.size());
  });
  driver_test_.runtime().RunUntil([&] { return tx2_ok.load(); });
  driver_test_.runtime().RunUntilIdle();
  EXPECT_FALSE(tx1_ok.load());

  // Complete the remaining first request -> tx1 resolves.
  driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkInEp).RequestCompleteAtIndex(0, ZX_OK, payload1.size());
  });
  driver_test_.runtime().RunUntil([&] { return tx1_ok.load(); });

  async_usb_impl = {};
  SafeStopDriver();
}

TEST_F(UsbAdbTest, BadStateAndCanceledCompletionsDoNotRequeueOrPumpTx) {
  auto usb_impl_sync = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl_sync, handler);

  auto async_usb_impl = fidl::WireClient<fadb::UsbAdbImpl>(
      usb_impl_sync.TakeClientEnd(), fdf::Dispatcher::GetCurrent()->async_dispatcher());

  // 1. Verify that a bulk OUT completion with ZX_ERR_BAD_STATE returns the request to bulk_out_ep_
  // without re-queuing it onto the hardware endpoint.
  std::atomic<bool> rx_completed = false;
  async_usb_impl->Receive().ThenExactlyOnce([&](auto& response) {
    ASSERT_TRUE(response.ok());
    EXPECT_TRUE(response->is_error());
    rx_completed = true;
  });

  driver_test_.runtime().RunUntil([&]() {
    size_t count = 0;
    driver_test_.RunInDriverContext(
        [&](UsbAdbDevice& dev) { count = UsbAdbTestHelper::RxRequestsCount(dev); });
    return count == 1u;
  });

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_ERR_BAD_STATE, 0);
  });

  driver_test_.runtime().RunUntil([&]() { return rx_completed.load(); });

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    EXPECT_EQ(env.fake_dev_->fake_endpoint(kBulkOutEp).pending_request_count(), kBulkRxCount - 1);
  });

  // 2. Queue two multi-chunk TX transfers totaling kBulkTxCount + 2 chunks (each under the 64 KiB
  // FIDL channel limit) so that all kBulkTxCount descriptors are in flight and 2 chunks of payload2
  // remain unqueued waiting for descriptors to return.
  std::vector<uint8_t> payload1(kVmoDataSize * 2, 0xAA);
  std::vector<uint8_t> payload2(kVmoDataSize * (kBulkTxCount - 1) + 2, 0xBB);
  std::atomic<bool> tx1_completed = false;
  std::atomic<zx_status_t> tx1_status = ZX_OK;
  std::atomic<bool> tx2_completed = false;
  std::atomic<zx_status_t> tx2_status = ZX_OK;
  async_usb_impl->QueueTx(fidl::VectorView<uint8_t>::FromExternal(payload1.data(), payload1.size()))
      .ThenExactlyOnce([&](auto& result) {
        ASSERT_TRUE(result.ok());
        tx1_status = result->is_error() ? result->error_value() : ZX_OK;
        tx1_completed = true;
      });
  async_usb_impl->QueueTx(fidl::VectorView<uint8_t>::FromExternal(payload2.data(), payload2.size()))
      .ThenExactlyOnce([&](auto& result) {
        ASSERT_TRUE(result.ok());
        tx2_status = result->is_error() ? result->error_value() : ZX_OK;
        tx2_completed = true;
      });

  constexpr size_t kInitialPayload2Start = kVmoDataSize * (kBulkTxCount - 2);
  driver_test_.runtime().RunUntil([&]() {
    size_t pending = 0;
    driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
      pending = env.fake_dev_->fake_endpoint(kBulkInEp).pending_request_count();
    });
    size_t tx_reqs = 0;
    driver_test_.RunInDriverContext(
        [&](UsbAdbDevice& dev) { tx_reqs = UsbAdbTestHelper::TxPendingReqsCount(dev); });
    return pending == kBulkTxCount && tx_reqs == 2u;
  });

  // Completing a bulk IN request with ZX_ERR_BAD_STATE must return the descriptor to bulk_in_ep_
  // without calling SendQueued() to pump the next unqueued chunk onto the endpoint.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkInEp).RequestComplete(ZX_ERR_BAD_STATE, 0);
  });
  driver_test_.runtime().RunUntil([&]() {
    bool processed = false;
    driver_test_.RunInDriverContext([&](UsbAdbDevice& dev) {
      processed = (UsbAdbTestHelper::BulkInEpPendingRequests(dev) == kBulkTxCount - 1) ||
                  (UsbAdbTestHelper::BackTxPendingStart(dev) > kInitialPayload2Start);
    });
    return processed;
  });
  driver_test_.RunInDriverContext([&](UsbAdbDevice& dev) {
    EXPECT_EQ(UsbAdbTestHelper::BulkInEpPendingRequests(dev), kBulkTxCount - 1);
    EXPECT_EQ(UsbAdbTestHelper::BackTxPendingStart(dev), kInitialPayload2Start);
  });
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    EXPECT_EQ(env.fake_dev_->fake_endpoint(kBulkInEp).pending_request_count(), kBulkTxCount - 1);
  });
  EXPECT_FALSE(tx1_completed.load());

  // Completing another bulk IN request with ZX_ERR_CANCELED must also not call SendQueued().
  // Because payload1 had 2 chunks and both have now completed, payload1 completes with its first
  // error status (ZX_ERR_BAD_STATE), leaving only the partially queued payload2 in
  // tx_pending_reqs_.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkInEp).RequestComplete(ZX_ERR_CANCELED, 0);
  });
  driver_test_.runtime().RunUntil([&]() { return tx1_completed.load(); });
  EXPECT_EQ(tx1_status.load(), ZX_ERR_BAD_STATE);
  driver_test_.RunInDriverContext([&](UsbAdbDevice& dev) {
    EXPECT_EQ(UsbAdbTestHelper::TxPendingReqsCount(dev), 1u);
    EXPECT_EQ(UsbAdbTestHelper::BulkInEpPendingRequests(dev), kBulkTxCount - 2);
    EXPECT_EQ(UsbAdbTestHelper::BackTxPendingStart(dev), kInitialPayload2Start);
  });
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    EXPECT_EQ(env.fake_dev_->fake_endpoint(kBulkInEp).pending_request_count(), kBulkTxCount - 2);
  });
  EXPECT_FALSE(tx2_completed.load());

  // 3. Complete all remaining in-flight chunks of the partially queued payload2 with
  // ZX_ERR_BAD_STATE. Even though 2 chunks of payload2 were never queued, payload2 must complete
  // promptly with ZX_ERR_BAD_STATE as soon as its last in-flight VMO returns, without waiting for
  // PurgeOfflineQueues().
  constexpr size_t kPayload2InFlightChunks = kBulkTxCount - 2;
  for (size_t i = 0; i < kPayload2InFlightChunks; ++i) {
    const size_t expected_remaining = kPayload2InFlightChunks - 1 - i;
    driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
      env.fake_dev_->fake_endpoint(kBulkInEp).RequestComplete(ZX_ERR_BAD_STATE, 0);
    });
    driver_test_.runtime().RunUntil([&]() {
      size_t in_flight = 0;
      driver_test_.RunInDriverContext(
          [&](UsbAdbDevice& dev) { in_flight = UsbAdbTestHelper::BulkInEpPendingRequests(dev); });
      return in_flight == expected_remaining;
    });
    if (expected_remaining > 0) {
      EXPECT_FALSE(tx2_completed.load());
    }
  }
  driver_test_.runtime().RunUntil([&]() { return tx2_completed.load(); });
  EXPECT_EQ(tx2_status.load(), ZX_ERR_BAD_STATE);
  driver_test_.RunInDriverContext(
      [&](UsbAdbDevice& dev) { EXPECT_EQ(UsbAdbTestHelper::TxPendingReqsCount(dev), 0u); });

  async_usb_impl = {};
  SafeStopDriver();
}

TEST_F(UsbAdbTest, PartiallyQueuedTxNonTeardownErrorDrainsBeforeNextTransfer) {
  auto usb_impl_sync = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl_sync, handler);

  auto async_usb_impl = fidl::WireClient<fadb::UsbAdbImpl>(
      usb_impl_sync.TakeClientEnd(), fdf::Dispatcher::GetCurrent()->async_dispatcher());

  // Queue three transfers whose total chunk count exceeds kBulkTxCount (2 + 15 + 1 = 18 > 16)
  // while keeping each individual FIDL QueueTx payload below the 64 KiB channel message limit:
  // - payload0 occupies 2 descriptors.
  // - payload1 has 15 chunks (kBulkTxCount - 1): 14 descriptors are queued and 1 chunk remains
  //   unqueued.
  // - payload2 (1 chunk) waits behind payload1 in tx_pending_reqs_.
  std::vector<uint8_t> payload0(kVmoDataSize * 2, 0xAA);
  std::vector<uint8_t> payload1(kVmoDataSize * (kBulkTxCount - 2) + 1, 0xCC);
  std::vector<uint8_t> payload2 = {0x11, 0x22, 0x33, 0x44};
  std::atomic<bool> tx0_completed = false;
  std::atomic<zx_status_t> tx0_status = ZX_OK;
  std::atomic<bool> tx1_completed = false;
  std::atomic<zx_status_t> tx1_status = ZX_OK;
  std::atomic<bool> tx2_completed = false;
  std::atomic<zx_status_t> tx2_status = ZX_OK;

  async_usb_impl->QueueTx(fidl::VectorView<uint8_t>::FromExternal(payload0.data(), payload0.size()))
      .ThenExactlyOnce([&](auto& result) {
        ASSERT_TRUE(result.ok());
        tx0_status = result->is_error() ? result->error_value() : ZX_OK;
        tx0_completed = true;
      });
  async_usb_impl->QueueTx(fidl::VectorView<uint8_t>::FromExternal(payload1.data(), payload1.size()))
      .ThenExactlyOnce([&](auto& result) {
        ASSERT_TRUE(result.ok());
        tx1_status = result->is_error() ? result->error_value() : ZX_OK;
        tx1_completed = true;
      });
  async_usb_impl->QueueTx(fidl::VectorView<uint8_t>::FromExternal(payload2.data(), payload2.size()))
      .ThenExactlyOnce([&](auto& result) {
        ASSERT_TRUE(result.ok());
        tx2_status = result->is_error() ? result->error_value() : ZX_OK;
        tx2_completed = true;
      });

  driver_test_.runtime().RunUntil([&]() {
    size_t pending = 0;
    driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
      pending = env.fake_dev_->fake_endpoint(kBulkInEp).pending_request_count();
    });
    size_t tx_reqs = 0;
    driver_test_.RunInDriverContext(
        [&](UsbAdbDevice& dev) { tx_reqs = UsbAdbTestHelper::TxPendingReqsCount(dev); });
    return pending == kBulkTxCount && tx_reqs == 3u;
  });

  // Fail the first chunk of payload1 (index 2, after payload0's 2 chunks) with a non-teardown
  // error (ZX_ERR_IO). SendQueued() must not queue payload1's remaining unqueued chunk or send
  // payload2 out of order while payload1 still has chunks in flight.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkInEp).RequestCompleteAtIndex(2, ZX_ERR_IO, 0);
  });
  driver_test_.runtime().RunUntil([&]() {
    size_t in_flight = 0;
    driver_test_.RunInDriverContext(
        [&](UsbAdbDevice& dev) { in_flight = UsbAdbTestHelper::BulkInEpPendingRequests(dev); });
    return in_flight == kBulkTxCount - 1;
  });
  EXPECT_FALSE(tx0_completed.load());
  EXPECT_FALSE(tx1_completed.load());
  EXPECT_FALSE(tx2_completed.load());

  // Complete payload0's 2 chunks with ZX_OK. Even though payload0 succeeds and triggers
  // SendQueued(), payload1 is now at the front of tx_pending_reqs_ with status == ZX_ERR_IO, so
  // SendQueued() must still hold off until payload1's remaining 13 in-flight chunks drain.
  for (size_t i = 0; i < 2; ++i) {
    driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
      env.fake_dev_->fake_endpoint(kBulkInEp).RequestComplete(ZX_OK, kVmoDataSize);
    });
  }
  driver_test_.runtime().RunUntil([&]() { return tx0_completed.load(); });
  EXPECT_EQ(tx0_status.load(), ZX_OK);
  driver_test_.RunInDriverContext([&](UsbAdbDevice& dev) {
    EXPECT_EQ(UsbAdbTestHelper::TxPendingReqsCount(dev), 2u);
    EXPECT_EQ(UsbAdbTestHelper::BulkInEpPendingRequests(dev), kBulkTxCount - 3);
    EXPECT_EQ(UsbAdbTestHelper::BackTxPendingStart(dev), 0u);
  });
  EXPECT_FALSE(tx1_completed.load());
  EXPECT_FALSE(tx2_completed.load());

  // Complete the remaining kBulkTxCount - 3 in-flight chunks of payload1. Once all in-flight
  // chunks drain, payload1 must complete with ZX_ERR_IO and SendQueued() must then submit payload2.
  for (size_t i = 0; i < kBulkTxCount - 3; ++i) {
    driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
      env.fake_dev_->fake_endpoint(kBulkInEp).RequestComplete(ZX_OK, kVmoDataSize);
    });
  }
  driver_test_.runtime().RunUntil([&]() { return tx1_completed.load(); });
  EXPECT_EQ(tx1_status.load(), ZX_ERR_IO);

  driver_test_.runtime().RunUntil([&]() {
    size_t pending = 0;
    driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
      pending = env.fake_dev_->fake_endpoint(kBulkInEp).pending_request_count();
    });
    return pending == 1u;
  });
  EXPECT_FALSE(tx2_completed.load());

  // Complete payload2's request -> payload2 succeeds.
  driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkInEp).RequestComplete(ZX_OK, payload2.size());
  });
  driver_test_.runtime().RunUntil([&]() { return tx2_completed.load(); });
  EXPECT_EQ(tx2_status.load(), ZX_OK);

  async_usb_impl = {};
  SafeStopDriver();
}

class UsbAdbScatterGatherTest : public UsbAdbTest {
 public:
  void SetUp() override {
    driver_test_.RunInEnvironmentTypeContext(
        [](UsbAdbEnvironment& env) { env.set_bulk_in_scatter_gather(true); });
    UsbAdbTest::SetUp();
  }
};

TEST_F(UsbAdbScatterGatherTest, BulkInUses16KiBVmoWhenScatterGatherSupported) {
  driver_test_.RunInDriverContext([](UsbAdbDevice& dev) {
    EXPECT_EQ(UsbAdbTestHelper::BulkTxVmoSize(dev), kScatterGatherBulkTxVmoSize);
  });

  auto usb_impl = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  fidl::WireClient<fadb::UsbAdbImpl> async_usb_impl(
      usb_impl.TakeClientEnd(), fdf::Dispatcher::GetCurrent()->async_dispatcher());

  std::vector<uint8_t> payload(kScatterGatherBulkTxVmoSize, 0x5a);
  std::atomic<bool> tx_done = false;
  async_usb_impl->QueueTx(fidl::VectorView<uint8_t>::FromExternal(payload.data(), payload.size()))
      .ThenExactlyOnce([&tx_done](auto& result) {
        ASSERT_TRUE(result.ok());
        EXPECT_TRUE(result->is_ok());
        tx_done = true;
      });

  // A 16 KiB write fits in a single scatter-gather bulk IN VMO request.
  driver_test_.runtime().RunUntil([&] {
    size_t pending = 0;
    driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
      pending = env.fake_dev_->fake_endpoint(kBulkInEp).pending_request_count();
    });
    return pending == 1u;
  });

  driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkInEp).RequestComplete(ZX_OK, payload.size());
  });
  driver_test_.runtime().RunUntil([&] { return tx_done.load(); });

  async_usb_impl = {};
  SafeStopDriver();
}

namespace {

TEST_F(UsbAdbTest, StopAdbCancelsPendingStartAdbDuringStop) {
  auto usb_impl1 = NormalStartAdb();
  EventHandler handler1;
  handler1.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl1, handler1);

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).set_hold_cancel(true);
    env.fake_dev_->fake_endpoint(kBulkInEp).set_hold_cancel(true);
  });

  auto dev_client_end = client_.TakeClientEnd();
  fidl::WireClient async_client(std::move(dev_client_end),
                                fdf::Dispatcher::GetCurrent()->async_dispatcher());
  std::atomic<bool> stop1_done = false;
  async_client->StopAdb().ThenExactlyOnce([&](auto& result) {
    auto done = fit::defer([&] { stop1_done = true; });
    EXPECT_TRUE(result.ok());
    if (result.ok()) {
      EXPECT_TRUE(result->is_ok());
    }
  });
  WaitForState(State::kStoppingForReconnect);
  handler1.expected_statuses_.emplace(0);
  ExpectHandleOneEventSafe(usb_impl1, handler1);
  usb_impl1 = {};

  auto [adb_client2, adb_server2] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  std::atomic<zx_status_t> start2_status = ZX_OK;
  std::atomic<bool> start2_done = false;
  async_client->StartAdb(std::move(adb_server2), {}, {}).ThenExactlyOnce([&](auto& result) {
    auto done = fit::defer([&] { start2_done = true; });
    EXPECT_TRUE(result.ok());
    if (result.ok()) {
      EXPECT_TRUE(result->is_error());
      if (result->is_error()) {
        start2_status = result->error_value();
      }
    }
  });
  WaitForPendingStartAdb();
  EXPECT_FALSE(start2_done.load());

  std::atomic<bool> stop2_done = false;
  async_client->StopAdb().ThenExactlyOnce([&](auto& result) {
    auto done = fit::defer([&] { stop2_done = true; });
    EXPECT_TRUE(result.ok());
    if (result.ok()) {
      EXPECT_TRUE(result->is_ok());
    }
  });

  driver_test_.runtime().RunUntil([&] { return start2_done.load(); });
  EXPECT_EQ(start2_status.load(), ZX_ERR_CANCELED);
  EXPECT_FALSE(stop1_done.load());
  EXPECT_FALSE(stop2_done.load());

  iface_client_ = {};
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).ReleaseCancelAll();
    env.fake_dev_->fake_endpoint(kBulkInEp).ReleaseCancelAll();
    env.fake_dev_->fake_endpoint(kBulkOutEp).set_hold_cancel(false);
    env.fake_dev_->fake_endpoint(kBulkInEp).set_hold_cancel(false);
    env.CancelAllUsbRequests();
  });

  driver_test_.runtime().RunUntil([&] { return stop1_done.load() && stop2_done.load(); });
  WaitForState(State::kAwaitingUsbConnection);

  adb_client2.reset();
  async_client = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StartAdbRetiresPeerClosedBindingImmediately) {
  auto [adb_client1, adb_server1] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  auto start1 = client_->StartAdb(std::move(adb_server1), {}, {});
  ASSERT_TRUE(start1.ok());
  ASSERT_TRUE(start1->is_ok());

  // Close the client channel without calling StopAdb() and immediately call StartAdb() with a new
  // channel before any async unbind callback runs.
  adb_client1.reset();

  auto [adb_client2, adb_server2] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  auto start2 = client_->StartAdb(std::move(adb_server2), {}, {});
  ASSERT_TRUE(start2.ok());
  EXPECT_TRUE(start2->is_ok()) << (start2->is_error() ? zx_status_get_string(start2->error_value())
                                                      : "");

  adb_client2.reset();
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, DriverStopFailsPendingStartAdbWithBadState) {
  auto usb_impl1 = NormalStartAdb();
  EventHandler handler1;
  handler1.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl1, handler1);

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).set_hold_cancel(true);
    env.fake_dev_->fake_endpoint(kBulkInEp).set_hold_cancel(true);
  });

  auto dev_client_end = client_.TakeClientEnd();
  fidl::WireClient async_client(std::move(dev_client_end),
                                fdf::Dispatcher::GetCurrent()->async_dispatcher());
  std::atomic<bool> stop_done = false;
  async_client->StopAdb().ThenExactlyOnce([&](auto& result) {
    auto done = fit::defer([&] { stop_done = true; });
    EXPECT_TRUE(result.ok());
    if (result.ok()) {
      EXPECT_TRUE(result->is_ok());
    }
  });
  WaitForState(State::kStoppingForReconnect);
  handler1.expected_statuses_.emplace(0);
  ExpectHandleOneEventSafe(usb_impl1, handler1);
  usb_impl1 = {};

  auto [adb_client2, adb_server2] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  std::atomic<zx_status_t> start2_status = ZX_OK;
  std::atomic<bool> start2_done = false;
  async_client->StartAdb(std::move(adb_server2), {}, {}).ThenExactlyOnce([&](auto& result) {
    auto done = fit::defer([&] { start2_done = true; });
    EXPECT_TRUE(result.ok());
    if (result.ok()) {
      EXPECT_TRUE(result->is_error());
      if (result->is_error()) {
        start2_status = result->error_value();
      }
    }
  });
  WaitForPendingStartAdb();
  EXPECT_FALSE(start2_done.load());

  // Once StopDriver() transitions the driver to kStoppingForUnbind, release the held CancelAll
  // calls so CheckUsbStopComplete() drains pending_start_adb_ with ZX_ERR_BAD_STATE.
  iface_client_ = {};
  fit::closure release_on_unbind;
  release_on_unbind = [&] {
    bool unbinding = false;
    driver_test_.RunInDriverContext([&](UsbAdbDevice& dev) {
      unbinding = (UsbAdbTestHelper::state(dev) == State::kStoppingForUnbind);
    });
    if (!unbinding) {
      async::PostTask(fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                      [&] { release_on_unbind(); });
      return;
    }
    driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
      env.fake_dev_->fake_endpoint(kBulkOutEp).ReleaseCancelAll();
      env.fake_dev_->fake_endpoint(kBulkInEp).ReleaseCancelAll();
      env.fake_dev_->fake_endpoint(kBulkOutEp).set_hold_cancel(false);
      env.fake_dev_->fake_endpoint(kBulkInEp).set_hold_cancel(false);
      env.CancelAllUsbRequests();
    });
  };
  async::PostTask(fdf::Dispatcher::GetCurrent()->async_dispatcher(), [&] { release_on_unbind(); });

  ASSERT_TRUE(driver_test_.StopDriver().is_ok());
  driver_stopped_ = true;

  driver_test_.runtime().RunUntil([&] { return stop_done.load() && start2_done.load(); });
  EXPECT_EQ(start2_status.load(), ZX_ERR_BAD_STATE);

  adb_client2.reset();
  async_client = {};
}

TEST_F(UsbAdbTest, PendingStartAdbPeerCloseRejectedOnStopComplete) {
  auto usb_impl1 = NormalStartAdb();
  EventHandler handler1;
  handler1.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl1, handler1);

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).set_hold_cancel(true);
    env.fake_dev_->fake_endpoint(kBulkInEp).set_hold_cancel(true);
  });

  auto dev_client_end = client_.TakeClientEnd();
  fidl::WireClient async_client(std::move(dev_client_end),
                                fdf::Dispatcher::GetCurrent()->async_dispatcher());
  std::atomic<bool> stop_done = false;
  async_client->StopAdb().ThenExactlyOnce([&](auto& result) {
    auto done = fit::defer([&] { stop_done = true; });
    EXPECT_TRUE(result.ok());
    if (result.ok()) {
      EXPECT_TRUE(result->is_ok());
    }
  });
  WaitForState(State::kStoppingForReconnect);
  handler1.expected_statuses_.emplace(0);
  ExpectHandleOneEventSafe(usb_impl1, handler1);
  usb_impl1 = {};

  auto [adb_client2, adb_server2] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  std::atomic<zx_status_t> start2_status = ZX_OK;
  std::atomic<bool> start2_done = false;
  async_client->StartAdb(std::move(adb_server2), {}, {}).ThenExactlyOnce([&](auto& result) {
    auto done = fit::defer([&] { start2_done = true; });
    EXPECT_TRUE(result.ok());
    if (result.ok()) {
      EXPECT_TRUE(result->is_error());
      if (result->is_error()) {
        start2_status = result->error_value();
      }
    }
  });
  WaitForPendingStartAdb();
  EXPECT_FALSE(start2_done.load());

  // Close the queued StartAdb client channel before reconnect teardown finishes.
  adb_client2.reset();

  iface_client_ = {};
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).ReleaseCancelAll();
    env.fake_dev_->fake_endpoint(kBulkInEp).ReleaseCancelAll();
    env.fake_dev_->fake_endpoint(kBulkOutEp).set_hold_cancel(false);
    env.fake_dev_->fake_endpoint(kBulkInEp).set_hold_cancel(false);
    env.CancelAllUsbRequests();
  });

  driver_test_.runtime().RunUntil([&] { return stop_done.load() && start2_done.load(); });
  EXPECT_EQ(start2_status.load(), ZX_ERR_CANCELED);
  WaitForState(State::kAwaitingUsbConnection);
  driver_test_.RunInDriverContext([](UsbAdbDevice& dev) {
    EXPECT_FALSE(UsbAdbTestHelper::has_adb_binding(dev));
    EXPECT_FALSE(UsbAdbTestHelper::has_pending_start_adb(dev));
  });

  async_client = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StartAdbRetiresPeerClosedPendingStartDuringStop) {
  auto usb_impl1 = NormalStartAdb();
  EventHandler handler1;
  handler1.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl1, handler1);

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).set_hold_cancel(true);
    env.fake_dev_->fake_endpoint(kBulkInEp).set_hold_cancel(true);
  });

  auto dev_client_end = client_.TakeClientEnd();
  fidl::WireClient async_client(std::move(dev_client_end),
                                fdf::Dispatcher::GetCurrent()->async_dispatcher());
  std::atomic<bool> stop_done = false;
  async_client->StopAdb().ThenExactlyOnce([&](auto& result) {
    auto done = fit::defer([&] { stop_done = true; });
    EXPECT_TRUE(result.ok());
    if (result.ok()) {
      EXPECT_TRUE(result->is_ok());
    }
  });
  WaitForState(State::kStoppingForReconnect);
  handler1.expected_statuses_.emplace(0);
  ExpectHandleOneEventSafe(usb_impl1, handler1);
  usb_impl1 = {};

  auto [adb_client2, adb_server2] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  std::atomic<zx_status_t> start2_status = ZX_OK;
  std::atomic<bool> start2_done = false;
  async_client->StartAdb(std::move(adb_server2), {}, {}).ThenExactlyOnce([&](auto& result) {
    auto done = fit::defer([&] { start2_done = true; });
    EXPECT_TRUE(result.ok());
    if (result.ok()) {
      EXPECT_TRUE(result->is_error());
      if (result->is_error()) {
        start2_status = result->error_value();
      }
    }
  });
  WaitForPendingStartAdb();
  EXPECT_FALSE(start2_done.load());

  // Close the queued StartAdb client channel and issue a successor StartAdb() while still stopping.
  adb_client2.reset();

  auto [adb_client3, adb_server3] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  std::atomic<zx_status_t> start3_status = ZX_ERR_INTERNAL;
  std::atomic<bool> start3_done = false;
  async_client->StartAdb(std::move(adb_server3), {}, {}).ThenExactlyOnce([&](auto& result) {
    auto done = fit::defer([&] { start3_done = true; });
    EXPECT_TRUE(result.ok());
    if (result.ok()) {
      start3_status = result->is_error() ? result->error_value() : ZX_OK;
    }
  });

  driver_test_.runtime().RunUntil([&] { return start2_done.load(); });
  EXPECT_EQ(start2_status.load(), ZX_ERR_CANCELED);
  WaitForPendingStartAdb();
  EXPECT_FALSE(start3_done.load());

  iface_client_ = {};
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).ReleaseCancelAll();
    env.fake_dev_->fake_endpoint(kBulkInEp).ReleaseCancelAll();
    env.fake_dev_->fake_endpoint(kBulkOutEp).set_hold_cancel(false);
    env.fake_dev_->fake_endpoint(kBulkInEp).set_hold_cancel(false);
    env.CancelAllUsbRequests();
  });

  driver_test_.runtime().RunUntil([&] { return stop_done.load() && start3_done.load(); });
  EXPECT_EQ(start3_status.load(), ZX_OK);
  WaitForState(State::kAwaitingUsbConnection);
  driver_test_.RunInDriverContext([](UsbAdbDevice& dev) {
    EXPECT_TRUE(UsbAdbTestHelper::has_adb_binding(dev));
    EXPECT_FALSE(UsbAdbTestHelper::has_pending_start_adb(dev));
  });

  adb_client3.reset();
  async_client = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, ConcurrentStartAdbDuringStopReturnsAlreadyBound) {
  auto usb_impl1 = NormalStartAdb();
  EventHandler handler1;
  handler1.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl1, handler1);

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).set_hold_cancel(true);
    env.fake_dev_->fake_endpoint(kBulkInEp).set_hold_cancel(true);
  });

  auto dev_client_end = client_.TakeClientEnd();
  fidl::WireClient async_client(std::move(dev_client_end),
                                fdf::Dispatcher::GetCurrent()->async_dispatcher());
  std::atomic<bool> stop_done = false;
  async_client->StopAdb().ThenExactlyOnce([&](auto& result) {
    auto done = fit::defer([&] { stop_done = true; });
    EXPECT_TRUE(result.ok());
    if (result.ok()) {
      EXPECT_TRUE(result->is_ok());
    }
  });
  WaitForState(State::kStoppingForReconnect);
  handler1.expected_statuses_.emplace(0);
  ExpectHandleOneEventSafe(usb_impl1, handler1);
  usb_impl1 = {};

  auto [adb_client2, adb_server2] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  std::atomic<zx_status_t> start2_status = ZX_ERR_INTERNAL;
  std::atomic<bool> start2_done = false;
  async_client->StartAdb(std::move(adb_server2), {}, {}).ThenExactlyOnce([&](auto& result) {
    auto done = fit::defer([&] { start2_done = true; });
    EXPECT_TRUE(result.ok());
    if (result.ok()) {
      start2_status = result->is_error() ? result->error_value() : ZX_OK;
    }
  });
  WaitForPendingStartAdb();
  EXPECT_FALSE(start2_done.load());

  // A second live StartAdb() while pending_start_adb_ is active fails with ZX_ERR_ALREADY_BOUND.
  auto [adb_client3, adb_server3] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  std::atomic<zx_status_t> start3_status = ZX_OK;
  std::atomic<bool> start3_done = false;
  async_client->StartAdb(std::move(adb_server3), {}, {}).ThenExactlyOnce([&](auto& result) {
    auto done = fit::defer([&] { start3_done = true; });
    EXPECT_TRUE(result.ok());
    if (result.ok()) {
      EXPECT_TRUE(result->is_error());
      if (result->is_error()) {
        start3_status = result->error_value();
      }
    }
  });
  driver_test_.runtime().RunUntil([&] { return start3_done.load(); });
  EXPECT_EQ(start3_status.load(), ZX_ERR_ALREADY_BOUND);
  EXPECT_FALSE(start2_done.load());

  iface_client_ = {};
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).ReleaseCancelAll();
    env.fake_dev_->fake_endpoint(kBulkInEp).ReleaseCancelAll();
    env.fake_dev_->fake_endpoint(kBulkOutEp).set_hold_cancel(false);
    env.fake_dev_->fake_endpoint(kBulkInEp).set_hold_cancel(false);
    env.CancelAllUsbRequests();
  });

  driver_test_.runtime().RunUntil([&] { return stop_done.load() && start2_done.load(); });
  EXPECT_EQ(start2_status.load(), ZX_OK);
  WaitForState(State::kAwaitingUsbConnection);
  driver_test_.RunInDriverContext(
      [](UsbAdbDevice& dev) { EXPECT_TRUE(UsbAdbTestHelper::has_adb_binding(dev)); });

  adb_client2.reset();
  adb_client3.reset();
  async_client = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StartAdbRetiresPeerClosedBindingWhileOnline) {
  auto usb_impl1 = NormalStartAdb();
  EventHandler handler1;
  handler1.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl1, handler1);

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).set_hold_cancel(true);
    env.fake_dev_->fake_endpoint(kBulkInEp).set_hold_cancel(true);
  });

  auto dev_client_end = client_.TakeClientEnd();
  fidl::WireClient async_client(std::move(dev_client_end),
                                fdf::Dispatcher::GetCurrent()->async_dispatcher());

  // Pause the driver dispatcher so StartAdb() is queued ahead of adb_binding_'s async unbind
  // callback while usb_impl1 is already peer-closed and State::kOnline is still active.
  auto [adb_client2, adb_server2] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  std::atomic<zx_status_t> start2_status = ZX_ERR_INTERNAL;
  std::atomic<bool> start2_done = false;
  {
    libsync::Completion gate_entered;
    libsync::Completion gate_release;
    libsync::Completion gate_exited;
    driver_test_.RunInDriverContext([&](UsbAdbDevice& dev) {
      ASSERT_EQ(async::PostTask(UsbAdbTestHelper::dispatcher(dev),
                                [&] {
                                  gate_entered.Signal();
                                  gate_release.Wait();
                                  gate_exited.Signal();
                                }),
                ZX_OK);
    });
    auto unblock = fit::defer([&] {
      gate_release.Signal();
      gate_exited.Wait();
    });
    gate_entered.Wait();

    async_client->StartAdb(std::move(adb_server2), {}, {}).ThenExactlyOnce([&](auto& result) {
      auto done = fit::defer([&] { start2_done = true; });
      EXPECT_TRUE(result.ok());
      if (result.ok()) {
        start2_status = result->is_error() ? result->error_value() : ZX_OK;
      }
    });
    usb_impl1 = {};
  }

  WaitForState(State::kStoppingForReconnect);
  WaitForPendingStartAdb();
  EXPECT_FALSE(start2_done.load());
  EXPECT_TRUE(HasFunctionEvent("reset_usb_on_stop"));
  EXPECT_TRUE(HasFunctionEvent("adb_client_connected_during_stop"));
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_EQ(env.fake_dev_->deconfigure_count(), 0u); });

  iface_client_ = {};
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).ReleaseCancelAll();
    env.fake_dev_->fake_endpoint(kBulkInEp).ReleaseCancelAll();
    env.fake_dev_->fake_endpoint(kBulkOutEp).set_hold_cancel(false);
    env.fake_dev_->fake_endpoint(kBulkInEp).set_hold_cancel(false);
    env.CancelAllUsbRequests();
  });

  driver_test_.runtime().RunUntil([&] { return start2_done.load(); });
  EXPECT_EQ(start2_status.load(), ZX_OK);
  WaitForState(State::kAwaitingUsbConnection);
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_EQ(env.fake_dev_->deconfigure_count(), 1u); });
  driver_test_.RunInDriverContext([](UsbAdbDevice& dev) {
    EXPECT_TRUE(UsbAdbTestHelper::has_adb_binding(dev));
    EXPECT_FALSE(UsbAdbTestHelper::has_pending_start_adb(dev));
  });

  adb_client2.reset();
  async_client = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StartAdbWithPeerClosedChannelWhileOnlineReturnsCanceled) {
  WaitConfigured();
  EnableUsb();
  WaitForState(State::kOnline);

  auto [adb_client, adb_server] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  adb_client.reset();

  auto start = client_->StartAdb(std::move(adb_server), {}, {});
  ASSERT_TRUE(start.ok());
  ASSERT_TRUE(start->is_error());
  EXPECT_EQ(start->error_value(), ZX_ERR_CANCELED);

  driver_test_.RunInDriverContext([](UsbAdbDevice& dev) {
    EXPECT_EQ(UsbAdbTestHelper::state(dev), State::kOnline);
    EXPECT_FALSE(UsbAdbTestHelper::has_adb_binding(dev));
  });
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_EQ(env.fake_dev_->deconfigure_count(), 0u); });

  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StopCompleteWaitsForAsyncDisableEndpoint) {
  auto usb_impl = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->set_hold_disable_endpoint(true); });

  std::atomic<bool> stop_done = false;
  auto dev_client_end = client_.TakeClientEnd();
  fidl::WireClient async_client(std::move(dev_client_end),
                                fdf::Dispatcher::GetCurrent()->async_dispatcher());
  async_client->StopAdb().Then([&](auto& result) {
    EXPECT_TRUE(result.ok()) << result.FormatDescription();
    if (result.ok()) {
      EXPECT_TRUE(result->is_ok());
    }
    stop_done = true;
  });

  WaitForState(State::kStoppingForReconnect);
  handler.expected_statuses_.emplace(0);
  ExpectHandleOneEventSafe(usb_impl, handler);

  // CancelAll completes immediately, while both DisableEndpoint calls remain held.
  driver_test_.runtime().RunUntil([&] {
    bool cancel_done = false;
    driver_test_.RunInDriverContext([&](UsbAdbDevice& dev) {
      cancel_done =
          UsbAdbTestHelper::CancelAllCompleted(dev) && UsbAdbTestHelper::AllRequestsReturned(dev);
    });
    size_t disabled_count = 0;
    driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
      disabled_count = env.fake_dev_->disabled_endpoints().size();
    });
    return cancel_done && disabled_count == 2u;
  });
  driver_test_.RunInDriverContext([](UsbAdbDevice& dev) {
    EXPECT_FALSE(UsbAdbTestHelper::DisableEndpointsCompleted(dev));
    EXPECT_EQ(UsbAdbTestHelper::state(dev), State::kStoppingForReconnect);
  });
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_EQ(env.fake_dev_->deconfigure_count(), 0u); });
  EXPECT_FALSE(stop_done.load());

  iface_client_ = {};
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->set_hold_disable_endpoint(false);
    env.fake_dev_->ReleaseDisableEndpoints();
  });

  driver_test_.runtime().RunUntil([&] { return stop_done.load(); });
  WaitForState(State::kAwaitingUsbConnection);
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_EQ(env.fake_dev_->deconfigure_count(), 1u); });

  usb_impl = {};
  async_client = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StopAdbDuringPendingReconfigureDeconfiguresUsb) {
  auto usb_impl = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->set_hold_disable_endpoint(true); });

  std::atomic<bool> unconfigured_done = false;
  std::atomic<bool> reconfigured_done = false;
  auto iface_client_end = iface_client_.TakeClientEnd();
  fidl::WireClient async_iface(std::move(iface_client_end),
                               fdf::Dispatcher::GetCurrent()->async_dispatcher());

  // 1. SetConfigured(false) moves the driver into kStoppingForReconnect.
  async_iface->SetConfigured(false, fuchsia_hardware_usb_descriptor::wire::UsbSpeed::kHigh)
      .Then([&](auto& result) {
        EXPECT_TRUE(result.ok()) << result.FormatDescription();
        if (result.ok()) {
          EXPECT_TRUE(result->is_ok());
        }
        unconfigured_done = true;
      });
  WaitForState(State::kStoppingForReconnect);

  // 2. Host sends SetConfigured(true) while still in kStoppingForReconnect, queueing a post-stop
  // endpoint reconfiguration.
  async_iface->SetConfigured(true, fuchsia_hardware_usb_descriptor::wire::UsbSpeed::kHigh)
      .Then([&](auto& result) {
        EXPECT_TRUE(result.ok()) << result.FormatDescription();
        if (result.ok()) {
          EXPECT_TRUE(result->is_ok());
        }
        reconfigured_done = true;
      });
  driver_test_.runtime().RunUntil([&] { return reconfigured_done.load(); });

  // 3. StopAdb() arrives before DisableEndpoint finishes. Because the host believes the interface
  // is configured, StopAdb() promotes the post-stop action to a USB reset and deconfigures USB
  // once DisableEndpoint finishes.
  std::atomic<bool> stop_done = false;
  auto dev_client_end = client_.TakeClientEnd();
  fidl::WireClient async_client(std::move(dev_client_end),
                                fdf::Dispatcher::GetCurrent()->async_dispatcher());
  async_client->StopAdb().Then([&](auto& result) {
    EXPECT_TRUE(result.ok()) << result.FormatDescription();
    if (result.ok()) {
      EXPECT_TRUE(result->is_ok());
    }
    stop_done = true;
  });
  handler.expected_statuses_.emplace(0);
  ExpectHandleOneEventSafe(usb_impl, handler);

  driver_test_.runtime().RunUntil([&] {
    size_t disabled_count = 0;
    driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
      disabled_count = env.fake_dev_->disabled_endpoints().size();
    });
    return disabled_count == 2u;
  });

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->set_hold_disable_endpoint(false);
    env.fake_dev_->ReleaseDisableEndpoints();
  });

  driver_test_.runtime().RunUntil([&] { return stop_done.load() && unconfigured_done.load(); });
  WaitForState(State::kAwaitingUsbConnection);
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_EQ(env.fake_dev_->deconfigure_count(), 1u); });

  usb_impl = {};
  async_client = {};
  async_iface = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, UsbFunctionPeerCloseDuringDisableEndpointDoesNotCrash) {
  auto usb_impl = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->set_hold_disable_endpoint(true); });

  std::atomic<bool> stop_done = false;
  auto dev_client_end = client_.TakeClientEnd();
  fidl::WireClient async_client(std::move(dev_client_end),
                                fdf::Dispatcher::GetCurrent()->async_dispatcher());
  async_client->StopAdb().Then([&](auto& result) {
    EXPECT_TRUE(result.ok()) << result.FormatDescription();
    if (result.ok()) {
      EXPECT_TRUE(result->is_ok());
    }
    stop_done = true;
  });

  WaitForState(State::kStoppingForReconnect);
  handler.expected_statuses_.emplace(0);
  ExpectHandleOneEventSafe(usb_impl, handler);

  driver_test_.runtime().RunUntil([&] {
    size_t disabled_count = 0;
    driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
      disabled_count = env.fake_dev_->disabled_endpoints().size();
    });
    return disabled_count == 2u;
  });

  // Closing the UsbFunction server channel while async DisableEndpoint calls are in flight tears
  // down the client transport before invoking DisableEndpoint callbacks -> CheckUsbStopComplete().
  iface_client_ = {};
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.usb_function_bindings_.RemoveAll();
    env.fake_dev_->fake_endpoint(kBulkOutEp).DisableAndCancelAll();
    env.fake_dev_->fake_endpoint(kBulkInEp).DisableAndCancelAll();
  });

  driver_test_.runtime().RunUntil([&] { return stop_done.load(); });
  WaitForState(State::kAwaitingUsbConnection);

  usb_impl = {};
  async_client = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, BulkOutIoRefusedRequeuesWithoutFailingReceive) {
  auto usb_impl_sync = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl_sync, handler);

  // 1. Complete all kBulkRxCount pre-posted Bulk OUT requests with ZX_ERR_IO_REFUSED while no
  //    adbd Receive() is pending. All requests must be re-queued immediately without filling
  //    pending_replies_ or starving bulk_out_ep_.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    ASSERT_EQ(env.fake_dev_->fake_endpoint(kBulkOutEp).pending_request_count(), kBulkRxCount);
    for (size_t i = 0; i < kBulkRxCount; ++i) {
      env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_ERR_IO_REFUSED, 0);
    }
  });

  driver_test_.runtime().RunUntil([&]() {
    size_t pending = 0;
    driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
      pending = env.fake_dev_->fake_endpoint(kBulkOutEp).pending_request_count();
    });
    return pending == kBulkRxCount;
  });

  driver_test_.RunInDriverContext(
      [](UsbAdbDevice& dev) { EXPECT_EQ(UsbAdbTestHelper::PendingRepliesCount(dev), 0u); });

  // 2. With a Receive() call actively parked, ZX_ERR_IO_REFUSED must NOT fail Receive(); the
  //    request is re-queued and the same Receive() succeeds when the next ZX_OK packet arrives.
  auto async_usb_impl = fidl::WireClient<fadb::UsbAdbImpl>(
      usb_impl_sync.TakeClientEnd(), fdf::Dispatcher::GetCurrent()->async_dispatcher());

  std::atomic<bool> rx_done = false;
  std::vector<uint8_t> received;
  async_usb_impl->Receive().ThenExactlyOnce([&](auto& response) {
    EXPECT_TRUE(response.ok()) << response.FormatDescription();
    if (response.ok()) {
      EXPECT_TRUE(response->is_ok()) << zx_status_get_string(response->error_value());
      if (response->is_ok()) {
        received.assign(response->value()->data.begin(), response->value()->data.end());
      }
    }
    rx_done = true;
  });

  driver_test_.runtime().RunUntil([&]() {
    size_t count = 0;
    driver_test_.RunInDriverContext(
        [&](UsbAdbDevice& dev) { count = UsbAdbTestHelper::RxRequestsCount(dev); });
    return count == 1u;
  });

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_ERR_IO_REFUSED, 0);
  });

  // Wait for the re-queued request to bring pending_request_count back to kBulkRxCount and verify
  // the parked Receive() did not fail.
  driver_test_.runtime().RunUntil([&]() {
    size_t pending = 0;
    driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
      pending = env.fake_dev_->fake_endpoint(kBulkOutEp).pending_request_count();
    });
    return pending == kBulkRxCount;
  });
  EXPECT_FALSE(rx_done.load());

  const std::vector<uint8_t> kPayload = {0x41, 0x42, 0x43, 0x44};
  driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, kPayload);
  });

  driver_test_.runtime().RunUntil([&]() { return rx_done.load(); });
  EXPECT_EQ(received, kPayload);

  async_usb_impl = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

}  // namespace

TEST_F(UsbAdbTest, StartAdbRejectsMismatchedOptionalEndpoints) {
  {
    auto [adb_client, adb_server] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
    auto [out_client, out_server] =
        fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    auto res = client_->StartAdb(std::move(adb_server), std::move(out_server), {});
    ASSERT_TRUE(res.ok());
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), ZX_ERR_INVALID_ARGS);
  }

  {
    auto [adb_client, adb_server] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
    auto [in_client, in_server] =
        fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    auto res = client_->StartAdb(std::move(adb_server), {}, std::move(in_server));
    ASSERT_TRUE(res.ok());
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), ZX_ERR_INVALID_ARGS);
  }

  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StartAdbForwardsExternalEndpoints) {
  auto expect_ownership_inspect = [&](std::string_view expected_out, std::string_view expected_in) {
    inspect::Inspector inspector;
    driver_test_.RunInDriverContext(
        [&](UsbAdbDevice& dev) { inspector = UsbAdbTestHelper::GetInspector(dev); });
    ASSERT_NO_FATAL_FAILURE(ReadInspect(inspector));
    const auto* root_node = hierarchy().GetByPath({"usb-adb-function"});
    ASSERT_NE(root_node, nullptr);
    const auto* out_prop =
        root_node->node().get_property<inspect::StringPropertyValue>("bulk_out_ownership");
    ASSERT_NE(out_prop, nullptr);
    EXPECT_EQ(out_prop->value(), expected_out);
    const auto* in_prop =
        root_node->node().get_property<inspect::StringPropertyValue>("bulk_in_ownership");
    ASSERT_NE(in_prop, nullptr);
    EXPECT_EQ(in_prop->value(), expected_in);
  };

  ASSERT_NO_FATAL_FAILURE(expect_ownership_inspect("internal", "internal"));

  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->clear_endpoint_ops(); });

  ExternalAdbClients clients = StartExternalAdb();
  ASSERT_NO_FATAL_FAILURE(expect_ownership_inspect("external_connected", "external_connected"));

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    std::vector<AdbFakeUsb::EndpointOp> expected = {
        {AdbFakeUsb::EndpointOpKind::kDisconnect, kBulkOutEp},
        {AdbFakeUsb::EndpointOpKind::kDisconnect, kBulkInEp},
        {AdbFakeUsb::EndpointOpKind::kConnect, kBulkOutEp},
        {AdbFakeUsb::EndpointOpKind::kConnect, kBulkInEp},
    };
    EXPECT_EQ(env.fake_dev_->endpoint_ops(), expected);
    env.fake_dev_->clear_endpoint_ops();
  });

  ASSERT_NO_FATAL_FAILURE(ConfigureExternalUsb());

  fidl::WireSyncClient<fadb::UsbAdbImpl> usb_impl(std::move(clients.adb));
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  // External endpoint mode leaves endpoint request submission to the caller.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    EXPECT_EQ(env.fake_dev_->fake_endpoint(kBulkOutEp).pending_request_count(), 0u);
    EXPECT_EQ(env.fake_dev_->fake_endpoint(kBulkInEp).pending_request_count(), 0u);
  });

  uint8_t byte = 0x42;
  auto tx_res = usb_impl->QueueTx(fidl::VectorView<uint8_t>::FromExternal(&byte, 1));
  ASSERT_TRUE(tx_res.ok());
  ASSERT_TRUE(tx_res->is_error());
  EXPECT_EQ(tx_res->error_value(), ZX_ERR_BAD_STATE);

  auto rx_res = usb_impl->Receive();
  ASSERT_TRUE(rx_res.ok());
  ASSERT_TRUE(rx_res->is_error());
  EXPECT_EQ(rx_res->error_value(), ZX_ERR_BAD_STATE);

  // External endpoint channels communicate directly with the USB function endpoints.
  fidl::WireSyncClient<fuchsia_hardware_usb_endpoint::Endpoint> out_ep(std::move(clients.bulk_out));
  fidl::WireSyncClient<fuchsia_hardware_usb_endpoint::Endpoint> in_ep(std::move(clients.bulk_in));
  auto out_cancel = out_ep->CancelAll();
  ASSERT_TRUE(out_cancel.ok());
  EXPECT_TRUE(out_cancel->is_ok());
  auto in_cancel = in_ep->CancelAll();
  ASSERT_TRUE(in_cancel.ok());
  EXPECT_TRUE(in_cancel->is_ok());

  iface_client_ = {};
  auto stop_res = client_->StopAdb();
  ASSERT_TRUE(stop_res.ok());
  EXPECT_TRUE(stop_res->is_ok());
  WaitForState(State::kAwaitingUsbConnection);
  ASSERT_NO_FATAL_FAILURE(
      expect_ownership_inspect("external_disconnected", "external_disconnected"));

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    std::vector<uint8_t> expected = {kBulkOutEp, kBulkInEp};
    EXPECT_EQ(env.fake_dev_->disconnected_endpoints(), expected);
  });
  WaitEndpointsClosed(out_ep.client_end().channel(), in_ep.client_end().channel());

  usb_impl = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StartAdbDefersEndpointConnectUntilStopCompletes) {
  auto usb_impl1 = NormalStartAdb();
  EventHandler handler1;
  handler1.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl1, handler1);

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->clear_endpoint_ops();
    env.fake_dev_->set_hold_disable_endpoint(true);
  });

  auto dev_client_end = client_.TakeClientEnd();
  fidl::WireClient async_client(std::move(dev_client_end),
                                fdf::Dispatcher::GetCurrent()->async_dispatcher());
  std::atomic<bool> stop_done = false;
  async_client->StopAdb().ThenExactlyOnce([&](auto& result) {
    auto done = fit::defer([&]() { stop_done = true; });
    EXPECT_TRUE(result.ok());
    if (result.ok()) {
      EXPECT_TRUE(result->is_ok());
    }
  });

  WaitForState(State::kStoppingForReconnect);
  handler1.expected_statuses_.emplace(fadb::StatusFlags(0));
  ExpectHandleOneEventSafe(usb_impl1, handler1);
  usb_impl1 = {};

  auto [adb_client2, adb_server2] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  auto [out_client2, out_server2] =
      fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto [in_client2, in_server2] =
      fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  std::atomic<bool> start2_done = false;
  async_client->StartAdb(std::move(adb_server2), std::move(out_server2), std::move(in_server2))
      .ThenExactlyOnce([&](auto& result) {
        auto done = fit::defer([&]() { start2_done = true; });
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          EXPECT_TRUE(result->is_ok());
        }
      });

  WaitForPendingStartAdb();
  EXPECT_FALSE(start2_done.load());
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_TRUE(env.fake_dev_->connected_endpoints().empty()); });

  iface_client_ = {};
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->set_hold_disable_endpoint(false);
    env.fake_dev_->ReleaseDisableEndpoints();
  });

  driver_test_.runtime().RunUntil([&]() { return stop_done.load() && start2_done.load(); });
  WaitForState(State::kAwaitingUsbConnection);
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    std::vector<uint8_t> expected = {kBulkOutEp, kBulkInEp};
    EXPECT_EQ(env.fake_dev_->connected_endpoints(), expected);
  });

  adb_client2.reset();
  out_client2.reset();
  in_client2.reset();
  async_client = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StartAdbPropagatesConnectToEndpointError) {
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->clear_endpoint_ops();
    env.fake_dev_->set_fail_connect_to_endpoint_addr(kBulkInEp, ZX_ERR_NO_RESOURCES);
  });

  auto [adb_client, adb_server] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  auto [out_client, out_server] =
      fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto [in_client, in_server] = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();

  auto res = client_->StartAdb(std::move(adb_server), std::move(out_server), std::move(in_server));
  ASSERT_TRUE(res.ok());
  ASSERT_TRUE(res->is_error());
  EXPECT_EQ(res->error_value(), ZX_ERR_NO_RESOURCES);

  // Failing bulk IN handoff rolls back bulk OUT via DisconnectEndpoint.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    std::vector<AdbFakeUsb::EndpointOp> expected_ops = {
        {AdbFakeUsb::EndpointOpKind::kDisconnect, kBulkOutEp},
        {AdbFakeUsb::EndpointOpKind::kDisconnect, kBulkInEp},
        {AdbFakeUsb::EndpointOpKind::kConnect, kBulkOutEp},
        {AdbFakeUsb::EndpointOpKind::kConnect, kBulkInEp},
        {AdbFakeUsb::EndpointOpKind::kDisconnect, kBulkOutEp},
    };
    EXPECT_EQ(env.fake_dev_->endpoint_ops(), expected_ops);
  });
  WaitEndpointsClosed(out_client.channel(), in_client.channel());

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->set_fail_connect_to_endpoint_addr(std::nullopt);
  });

  ExternalAdbClients clients2 = StartExternalAdb();
  clients2 = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StartAdbExternalEndpointsDisconnectOnStopAdbOffline) {
  ExternalAdbClients clients = StartExternalAdb();

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->clear_endpoint_ops();
    env.fake_dev_->clear_disabled_endpoints();
  });

  auto stop_res = client_->StopAdb();
  ASSERT_TRUE(stop_res.ok());
  ASSERT_TRUE(stop_res->is_ok());

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    EXPECT_TRUE(env.fake_dev_->disabled_endpoints().empty());
    std::vector<uint8_t> expected = {kBulkOutEp, kBulkInEp};
    EXPECT_EQ(env.fake_dev_->disconnected_endpoints(), expected);
  });
  WaitEndpointsClosed(clients.bulk_out.channel(), clients.bulk_in.channel());

  // A subsequent external-endpoint session binds cleanly after offline teardown.
  ExternalAdbClients clients2 = StartExternalAdb();
  clients2 = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StartAdbExternalEndpointsDisconnectOnUnbindOfflineAndOnline) {
  // Offline client unbind disconnects caller-owned endpoints synchronously.
  {
    ExternalAdbClients clients = StartExternalAdb();

    driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
      env.fake_dev_->clear_endpoint_ops();
      env.fake_dev_->clear_disabled_endpoints();
    });

    clients.adb.reset();
    driver_test_.runtime().RunUntil([&]() {
      size_t count = 0;
      driver_test_.RunInEnvironmentTypeContext(
          [&](UsbAdbEnvironment& env) { count = env.fake_dev_->disconnected_endpoints().size(); });
      return count == 2u;
    });

    driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
      EXPECT_TRUE(env.fake_dev_->disabled_endpoints().empty());
      std::vector<uint8_t> expected = {kBulkOutEp, kBulkInEp};
      EXPECT_EQ(env.fake_dev_->disconnected_endpoints(), expected);
    });
    WaitEndpointsClosed(clients.bulk_out.channel(), clients.bulk_in.channel());
  }

  // Online client unbind disconnects caller-owned endpoints after DisableEndpoint completes.
  {
    ExternalAdbClients clients = StartExternalAdb();
    ASSERT_NO_FATAL_FAILURE(ConfigureExternalUsb());

    driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
      env.fake_dev_->clear_endpoint_ops();
      env.fake_dev_->clear_disabled_endpoints();
      env.fake_dev_->set_hold_disable_endpoint(true);
    });

    iface_client_ = {};
    clients.adb.reset();
    WaitForState(State::kStoppingForReconnect);
    driver_test_.runtime().RunUntil([&]() {
      size_t disabled_count = 0;
      driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
        disabled_count = env.fake_dev_->disabled_endpoints().size();
      });
      return disabled_count == 2u;
    });
    driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
      EXPECT_TRUE(env.fake_dev_->disconnected_endpoints().empty());
    });

    driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
      env.fake_dev_->set_hold_disable_endpoint(false);
      env.fake_dev_->ReleaseDisableEndpoints();
    });
    WaitForState(State::kAwaitingUsbConnection);

    driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
      std::vector<uint8_t> expected = {kBulkOutEp, kBulkInEp};
      EXPECT_EQ(env.fake_dev_->disabled_endpoints(), expected);
      EXPECT_EQ(env.fake_dev_->disconnected_endpoints(), expected);
    });
    WaitEndpointsClosed(clients.bulk_out.channel(), clients.bulk_in.channel());
  }

  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StartAdbExternalEndpointsDisconnectOnDriverStop) {
  ExternalAdbClients clients = StartExternalAdb();
  ASSERT_NO_FATAL_FAILURE(ConfigureExternalUsb());

  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->clear_endpoint_ops(); });

  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    std::vector<uint8_t> expected = {kBulkOutEp, kBulkInEp};
    EXPECT_EQ(env.fake_dev_->disconnected_endpoints(), expected);
  });
  WaitEndpointsClosed(clients.bulk_out.channel(), clients.bulk_in.channel());
}

TEST_F(UsbAdbTest, StartAdbExternalEndpointsDisconnectOnDriverStopOffline) {
  ExternalAdbClients clients = StartExternalAdb();

  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->clear_endpoint_ops(); });

  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    std::vector<uint8_t> expected = {kBulkOutEp, kBulkInEp};
    EXPECT_EQ(env.fake_dev_->disconnected_endpoints(), expected);
  });
  WaitEndpointsClosed(clients.bulk_out.channel(), clients.bulk_in.channel());
}

TEST_F(UsbAdbTest, SetConfiguredFalseWithActiveExternalEndpointsDoesNotDisconnect) {
  ExternalAdbClients clients = StartExternalAdb();
  ASSERT_NO_FATAL_FAILURE(ConfigureExternalUsb());

  fidl::WireSyncClient<fadb::UsbAdbImpl> usb_impl(std::move(clients.adb));
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->clear_endpoint_ops(); });

  ASSERT_TRUE(iface_client_
                  ->SetConfigured({{
                      .configured = false,
                      .speed = fdescriptor::UsbSpeed::kHigh,
                  }})
                  .is_ok());
  WaitForState(State::kAwaitingUsbConnection);
  handler.expected_statuses_.emplace(fadb::StatusFlags(0));
  ExpectHandleOneEventSafe(usb_impl, handler);

  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_TRUE(env.fake_dev_->disconnected_endpoints().empty()); });

  // Endpoints remain bound and usable across SetConfigured(false) -> SetConfigured(true).
  fidl::WireSyncClient<fuchsia_hardware_usb_endpoint::Endpoint> out_ep(std::move(clients.bulk_out));
  fidl::WireSyncClient<fuchsia_hardware_usb_endpoint::Endpoint> in_ep(std::move(clients.bulk_in));
  auto out_cancel1 = out_ep->CancelAll();
  ASSERT_TRUE(out_cancel1.ok());
  EXPECT_TRUE(out_cancel1->is_ok());
  auto in_cancel1 = in_ep->CancelAll();
  ASSERT_TRUE(in_cancel1.ok());
  EXPECT_TRUE(in_cancel1->is_ok());

  ASSERT_TRUE(iface_client_
                  ->SetConfigured({{
                      .configured = true,
                      .speed = fdescriptor::UsbSpeed::kHigh,
                  }})
                  .is_ok());
  WaitForState(State::kOnline);
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);
  auto out_cancel2 = out_ep->CancelAll();
  ASSERT_TRUE(out_cancel2.ok());
  EXPECT_TRUE(out_cancel2->is_ok());
  auto in_cancel2 = in_ep->CancelAll();
  ASSERT_TRUE(in_cancel2.ok());
  EXPECT_TRUE(in_cancel2->is_ok());

  iface_client_ = {};
  auto stop_res = client_->StopAdb();
  ASSERT_TRUE(stop_res.ok());
  EXPECT_TRUE(stop_res->is_ok());
  WaitForState(State::kAwaitingUsbConnection);

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    std::vector<uint8_t> expected = {kBulkOutEp, kBulkInEp};
    EXPECT_EQ(env.fake_dev_->disconnected_endpoints(), expected);
  });

  usb_impl = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StartAdbExternalEndpointsWhileOnlineResetsUsbAndReclaimsInternalPool) {
  // Host enumerates before any ADB client connects, queueing all internal bulk OUT requests.
  EnableUsb();

  // Complete one internal bulk OUT packet so it sits buffered in `pending_replies_`.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->fake_endpoint(kBulkOutEp).RequestComplete(ZX_OK, kAdbHeaderSize);
  });
  driver_test_.runtime().RunUntil([&]() {
    size_t pending = 0;
    driver_test_.RunInDriverContext(
        [&](UsbAdbDevice& dev) { pending = UsbAdbTestHelper::PendingRepliesCount(dev); });
    return pending == 1u;
  });

  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->clear_endpoint_ops(); });
  iface_client_ = {};

  ExternalAdbClients clients = StartExternalAdb();

  // Handoff resets USB so internal bulk OUT requests drain before closing, leaving no leaked
  // in-flight requests and keeping the session offline until the host re-enumerates.
  WaitForState(State::kAwaitingUsbConnection);
  driver_test_.RunInDriverContext([](UsbAdbDevice& dev) {
    EXPECT_EQ(UsbAdbTestHelper::BulkOutEpPendingRequests(dev), 0u);
    EXPECT_EQ(UsbAdbTestHelper::PendingRepliesCount(dev), 0u);
  });
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    EXPECT_GE(env.fake_dev_->deconfigure_count(), 1u);
    std::vector<AdbFakeUsb::EndpointOp> expected = {
        {AdbFakeUsb::EndpointOpKind::kDisconnect, kBulkOutEp},
        {AdbFakeUsb::EndpointOpKind::kDisconnect, kBulkInEp},
        {AdbFakeUsb::EndpointOpKind::kConnect, kBulkOutEp},
        {AdbFakeUsb::EndpointOpKind::kConnect, kBulkInEp},
    };
    EXPECT_EQ(env.fake_dev_->endpoint_ops(), expected);
  });

  // No premature kOnline event was emitted prior to host re-enumeration.
  zx_signals_t observed = 0;
  EXPECT_EQ(
      clients.adb.channel().wait_one(ZX_CHANNEL_READABLE, zx::time::infinite_past(), &observed),
      ZX_ERR_TIMED_OUT);

  ASSERT_NO_FATAL_FAILURE(ConfigureExternalUsb());
  fidl::WireSyncClient<fadb::UsbAdbImpl> usb_impl(std::move(clients.adb));
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  usb_impl = {};
  clients.bulk_out.reset();
  clients.bulk_in.reset();
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StartAdbRejectsLegacyAfterExternalHandoffIdleAndDuringStop) {
  ExternalAdbClients clients = StartExternalAdb();
  ASSERT_NO_FATAL_FAILURE(ConfigureExternalUsb());

  // Hold DisableEndpoint while stopping so a legacy StartAdb arrives during kStoppingForReconnect.
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->set_hold_disable_endpoint(true); });

  auto dev_client_end = client_.TakeClientEnd();
  fidl::WireClient async_client(std::move(dev_client_end),
                                fdf::Dispatcher::GetCurrent()->async_dispatcher());
  std::atomic<bool> stop_done = false;
  async_client->StopAdb().ThenExactlyOnce([&](auto& result) {
    auto done = fit::defer([&]() { stop_done = true; });
    EXPECT_TRUE(result.ok());
    if (result.ok()) {
      EXPECT_TRUE(result->is_ok());
    }
  });
  WaitForState(State::kStoppingForReconnect);

  auto [legacy_client, legacy_server] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  std::atomic<bool> legacy_done = false;
  async_client->StartAdb(std::move(legacy_server), {}, {}).ThenExactlyOnce([&](auto& result) {
    auto done = fit::defer([&]() { legacy_done = true; });
    EXPECT_TRUE(result.ok());
    if (result.ok()) {
      EXPECT_TRUE(result->is_error());
      if (result->is_error()) {
        EXPECT_EQ(result->error_value(), ZX_ERR_BAD_STATE);
      }
    }
  });
  driver_test_.runtime().RunUntil([&]() { return legacy_done.load(); });

  // The rejected legacy call must not occupy pending_start_adb_; a valid external call queues.
  auto [adb_client2, adb_server2] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  auto [out_client2, out_server2] =
      fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto [in_client2, in_server2] =
      fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  std::atomic<bool> start2_done = false;
  async_client->StartAdb(std::move(adb_server2), std::move(out_server2), std::move(in_server2))
      .ThenExactlyOnce([&](auto& result) {
        auto done = fit::defer([&]() { start2_done = true; });
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          EXPECT_TRUE(result->is_ok());
        }
      });
  WaitForPendingStartAdb();

  iface_client_ = {};
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->set_hold_disable_endpoint(false);
    env.fake_dev_->ReleaseDisableEndpoints();
  });
  driver_test_.runtime().RunUntil([&]() { return stop_done.load() && start2_done.load(); });
  WaitForState(State::kAwaitingUsbConnection);

  // Stop the second external session and verify legacy StartAdb is also rejected while idle.
  std::atomic<bool> stop2_done = false;
  async_client->StopAdb().ThenExactlyOnce([&](auto& result) {
    auto done = fit::defer([&]() { stop2_done = true; });
    EXPECT_TRUE(result.ok());
    if (result.ok()) {
      EXPECT_TRUE(result->is_ok());
    }
  });
  driver_test_.runtime().RunUntil([&]() { return stop2_done.load(); });

  auto [legacy_client2, legacy_server2] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  std::atomic<bool> legacy2_done = false;
  async_client->StartAdb(std::move(legacy_server2), {}, {}).ThenExactlyOnce([&](auto& result) {
    auto done = fit::defer([&]() { legacy2_done = true; });
    EXPECT_TRUE(result.ok());
    if (result.ok()) {
      EXPECT_TRUE(result->is_error());
      if (result->is_error()) {
        EXPECT_EQ(result->error_value(), ZX_ERR_BAD_STATE);
      }
    }
  });
  driver_test_.runtime().RunUntil([&]() { return legacy2_done.load(); });

  clients = {};
  adb_client2.reset();
  out_client2.reset();
  in_client2.reset();
  async_client = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StartAdbDisconnectEndpointFailurePreservesLegacyAndRetriesPartialHandoff) {
  // Failing bulk OUT disconnect with ZX_ERR_NOT_SUPPORTED leaves internal endpoints intact so a
  // legacy caller can still start cleanly.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->clear_endpoint_ops();
    env.fake_dev_->set_fail_disconnect_endpoint_addr(kBulkOutEp, ZX_ERR_NOT_SUPPORTED);
  });
  {
    auto [adb_client, adb_server] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
    auto [out_client, out_server] =
        fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    auto [in_client, in_server] =
        fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    auto res =
        client_->StartAdb(std::move(adb_server), std::move(out_server), std::move(in_server));
    ASSERT_TRUE(res.ok());
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), ZX_ERR_NOT_SUPPORTED);
  }
  {
    auto [adb_client, adb_server] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
    auto legacy_res = client_->StartAdb(std::move(adb_server), {}, {});
    ASSERT_TRUE(legacy_res.ok());
    EXPECT_TRUE(legacy_res->is_ok());
    auto stop_res = client_->StopAdb();
    ASSERT_TRUE(stop_res.ok());
    EXPECT_TRUE(stop_res->is_ok());
  }

  // Failing bulk IN disconnect after bulk OUT handoff leaves bulk OUT handed off; retrying skips
  // bulk OUT disconnect and completes bulk IN disconnect cleanly.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->clear_endpoint_ops();
    env.fake_dev_->set_fail_disconnect_endpoint_addr(kBulkInEp, ZX_ERR_IO);
  });
  {
    auto [adb_client, adb_server] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
    auto [out_client, out_server] =
        fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    auto [in_client, in_server] =
        fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    auto res =
        client_->StartAdb(std::move(adb_server), std::move(out_server), std::move(in_server));
    ASSERT_TRUE(res.ok());
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), ZX_ERR_IO);
  }
  {
    auto [adb_client, adb_server] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
    auto legacy_res = client_->StartAdb(std::move(adb_server), {}, {});
    ASSERT_TRUE(legacy_res.ok());
    ASSERT_TRUE(legacy_res->is_error());
    EXPECT_EQ(legacy_res->error_value(), ZX_ERR_BAD_STATE);
  }

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->clear_endpoint_ops();
    env.fake_dev_->set_fail_disconnect_endpoint_addr(std::nullopt);
  });
  ExternalAdbClients clients = StartExternalAdb();
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    std::vector<AdbFakeUsb::EndpointOp> expected = {
        {AdbFakeUsb::EndpointOpKind::kDisconnect, kBulkInEp},
        {AdbFakeUsb::EndpointOpKind::kConnect, kBulkOutEp},
        {AdbFakeUsb::EndpointOpKind::kConnect, kBulkInEp},
    };
    EXPECT_EQ(env.fake_dev_->endpoint_ops(), expected);
  });

  clients = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StartAdbExternalEndpointsDuringPendingReconfigureConnectsBeforeEnable) {
  EnableUsb();

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->clear_endpoint_ops();
    env.fake_dev_->set_hold_disable_endpoint(true);
  });

  auto iface_client_end = iface_client_.TakeClientEnd();
  fidl::Client async_iface(std::move(iface_client_end),
                           fdf::Dispatcher::GetCurrent()->async_dispatcher());
  std::atomic<bool> unconfigure_done = false;
  async_iface
      ->SetConfigured({{
          .configured = false,
          .speed = fdescriptor::UsbSpeed::kHigh,
      }})
      .ThenExactlyOnce([&](auto& result) {
        auto done = fit::defer([&]() { unconfigure_done = true; });
        EXPECT_TRUE(result.is_ok());
      });
  WaitForState(State::kStoppingForReconnect);

  // Queue a pending host reconfiguration before stop finishes.
  std::atomic<bool> reconfigure_done = false;
  async_iface
      ->SetConfigured({{
          .configured = true,
          .speed = fdescriptor::UsbSpeed::kHigh,
      }})
      .ThenExactlyOnce([&](auto& result) {
        auto done = fit::defer([&]() { reconfigure_done = true; });
        EXPECT_TRUE(result.is_ok());
      });
  driver_test_.runtime().RunUntil([&]() { return reconfigure_done.load(); });

  // Queue an external-endpoint StartAdb while stopping with kReconfigure pending.
  auto dev_client_end = client_.TakeClientEnd();
  fidl::WireClient async_client(std::move(dev_client_end),
                                fdf::Dispatcher::GetCurrent()->async_dispatcher());
  auto [adb_client, adb_server] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  auto [out_client, out_server] =
      fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto [in_client, in_server] = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  std::atomic<bool> start_done = false;
  async_client->StartAdb(std::move(adb_server), std::move(out_server), std::move(in_server))
      .ThenExactlyOnce([&](auto& result) {
        auto done = fit::defer([&]() { start_done = true; });
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          EXPECT_TRUE(result->is_ok());
        }
      });
  WaitForPendingStartAdb();

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->set_hold_disable_endpoint(false);
    env.fake_dev_->ReleaseDisableEndpoints();
  });

  driver_test_.runtime().RunUntil([&]() { return unconfigure_done.load() && start_done.load(); });
  WaitForState(State::kOnline);

  // External endpoints were handed off before EnableEndpoints(), so no internal RX requests were
  // queued and the new client received kOnline from the pending reconfiguration.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    EXPECT_EQ(env.fake_dev_->fake_endpoint(kBulkOutEp).pending_request_count(), 0u);
    EXPECT_EQ(env.fake_dev_->fake_endpoint(kBulkInEp).pending_request_count(), 0u);
  });
  driver_test_.RunInDriverContext(
      [](UsbAdbDevice& dev) { EXPECT_EQ(UsbAdbTestHelper::BulkOutEpPendingRequests(dev), 0u); });

  fidl::WireSyncClient<fadb::UsbAdbImpl> usb_impl(std::move(adb_client));
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  usb_impl = {};
  out_client.reset();
  in_client.reset();
  async_client = {};
  async_iface = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StopAdbDuringSetConfiguredFalseDisconnectsExternalEndpointsAfterDisable) {
  ExternalAdbClients clients = StartExternalAdb();
  ASSERT_NO_FATAL_FAILURE(ConfigureExternalUsb());

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->clear_endpoint_ops();
    env.fake_dev_->clear_disabled_endpoints();
    env.fake_dev_->set_hold_disable_endpoint(true);
  });

  auto iface_client_end = iface_client_.TakeClientEnd();
  fidl::Client async_iface(std::move(iface_client_end),
                           fdf::Dispatcher::GetCurrent()->async_dispatcher());
  std::atomic<bool> unconfigure_done = false;
  async_iface
      ->SetConfigured({{
          .configured = false,
          .speed = fdescriptor::UsbSpeed::kHigh,
      }})
      .ThenExactlyOnce([&](auto& result) {
        auto done = fit::defer([&]() { unconfigure_done = true; });
        EXPECT_TRUE(result.is_ok());
      });
  WaitForState(State::kStoppingForReconnect);
  driver_test_.runtime().RunUntil([&]() {
    size_t disabled_count = 0;
    driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
      disabled_count = env.fake_dev_->disabled_endpoints().size();
    });
    return disabled_count == 2u;
  });

  auto dev_client_end = client_.TakeClientEnd();
  fidl::WireClient async_client(std::move(dev_client_end),
                                fdf::Dispatcher::GetCurrent()->async_dispatcher());
  std::atomic<bool> stop_done = false;
  async_client->StopAdb().ThenExactlyOnce([&](auto& result) {
    auto done = fit::defer([&]() { stop_done = true; });
    EXPECT_TRUE(result.ok());
    if (result.ok()) {
      EXPECT_TRUE(result->is_ok());
    }
  });
  driver_test_.runtime().RunUntilIdle();
  EXPECT_FALSE(stop_done.load());
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_TRUE(env.fake_dev_->disconnected_endpoints().empty()); });

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->set_hold_disable_endpoint(false);
    env.fake_dev_->ReleaseDisableEndpoints();
  });
  driver_test_.runtime().RunUntil([&]() { return unconfigure_done.load() && stop_done.load(); });
  WaitForState(State::kAwaitingUsbConnection);

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    std::vector<uint8_t> expected = {kBulkOutEp, kBulkInEp};
    EXPECT_EQ(env.fake_dev_->disconnected_endpoints(), expected);
  });
  WaitEndpointsClosed(clients.bulk_out.channel(), clients.bulk_in.channel());

  clients = {};
  async_client = {};
  async_iface = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StopDriverDuringSetConfiguredFalseFailsQueuedExternalStartAdb) {
  ExternalAdbClients clients = StartExternalAdb();
  ASSERT_NO_FATAL_FAILURE(ConfigureExternalUsb());

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->clear_endpoint_ops();
    env.fake_dev_->clear_disabled_endpoints();
    env.fake_dev_->set_hold_disable_endpoint(true);
  });

  auto iface_client_end = iface_client_.TakeClientEnd();
  fidl::Client async_iface(std::move(iface_client_end),
                           fdf::Dispatcher::GetCurrent()->async_dispatcher());
  std::atomic<bool> unconfigure_done = false;
  async_iface
      ->SetConfigured({{
          .configured = false,
          .speed = fdescriptor::UsbSpeed::kHigh,
      }})
      .ThenExactlyOnce([&](auto& result) {
        auto done = fit::defer([&]() { unconfigure_done = true; });
        EXPECT_TRUE(result.is_ok());
      });
  WaitForState(State::kStoppingForReconnect);
  driver_test_.runtime().RunUntil([&]() {
    size_t disabled_count = 0;
    driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
      disabled_count = env.fake_dev_->disabled_endpoints().size();
    });
    return disabled_count == 2u;
  });

  auto dev_client_end = client_.TakeClientEnd();
  fidl::WireClient async_client(std::move(dev_client_end),
                                fdf::Dispatcher::GetCurrent()->async_dispatcher());
  std::atomic<bool> stop_done = false;
  async_client->StopAdb().ThenExactlyOnce([&](auto& result) {
    auto done = fit::defer([&]() { stop_done = true; });
    EXPECT_TRUE(result.ok());
    if (result.ok()) {
      EXPECT_TRUE(result->is_ok());
    }
  });
  driver_test_.runtime().RunUntilIdle();

  auto [adb_client2, adb_server2] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  auto [out_client2, out_server2] =
      fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto [in_client2, in_server2] =
      fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  std::atomic<zx_status_t> start2_status = ZX_OK;
  std::atomic<bool> start2_done = false;
  async_client->StartAdb(std::move(adb_server2), std::move(out_server2), std::move(in_server2))
      .ThenExactlyOnce([&](auto& result) {
        auto done = fit::defer([&]() { start2_done = true; });
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          EXPECT_TRUE(result->is_error());
          if (result->is_error()) {
            start2_status = result->error_value();
          }
        }
      });
  WaitForPendingStartAdb();
  EXPECT_FALSE(start2_done.load());

  // Once StopDriver() transitions the driver to kStoppingForUnbind, release the held
  // DisableEndpoint calls so CheckUsbStopComplete() disconnects the active external endpoints and
  // fails the queued external StartAdb with ZX_ERR_BAD_STATE.
  fit::closure release_on_unbind;
  release_on_unbind = [&] {
    bool unbinding = false;
    driver_test_.RunInDriverContext([&](UsbAdbDevice& dev) {
      unbinding = (UsbAdbTestHelper::state(dev) == State::kStoppingForUnbind);
    });
    if (!unbinding) {
      async::PostTask(fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                      [&] { release_on_unbind(); });
      return;
    }
    driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
      env.fake_dev_->set_hold_disable_endpoint(false);
      env.fake_dev_->ReleaseDisableEndpoints();
    });
  };
  async::PostTask(fdf::Dispatcher::GetCurrent()->async_dispatcher(), [&] { release_on_unbind(); });

  ASSERT_TRUE(driver_test_.StopDriver().is_ok());
  driver_stopped_ = true;

  driver_test_.runtime().RunUntil(
      [&]() { return unconfigure_done.load() && stop_done.load() && start2_done.load(); });
  EXPECT_EQ(start2_status.load(), ZX_ERR_BAD_STATE);
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    std::vector<uint8_t> expected = {kBulkOutEp, kBulkInEp};
    EXPECT_EQ(env.fake_dev_->disconnected_endpoints(), expected);
  });
  WaitEndpointsClosed(clients.bulk_out.channel(), clients.bulk_in.channel());
  WaitEndpointsClosed(out_client2.channel(), in_client2.channel());
  zx_signals_t observed = 0;
  EXPECT_EQ(adb_client2.channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(), &observed),
            ZX_OK);

  clients = {};
  adb_client2.reset();
  out_client2.reset();
  in_client2.reset();
  async_client = {};
  async_iface = {};
}

TEST_F(UsbAdbTest, SetConfiguredFalseDisconnectsExternalEndpointsWhenClientPeerCloses) {
  ExternalAdbClients clients = StartExternalAdb();
  ASSERT_NO_FATAL_FAILURE(ConfigureExternalUsb());

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->clear_endpoint_ops();
    env.fake_dev_->clear_disabled_endpoints();
    env.fake_dev_->set_hold_disable_endpoint(true);
  });

  auto iface_client_end = iface_client_.TakeClientEnd();
  fidl::Client async_iface(std::move(iface_client_end),
                           fdf::Dispatcher::GetCurrent()->async_dispatcher());
  std::atomic<bool> unconfigure_done = false;
  std::vector<uint8_t> disconnected_on_unconfigure;
  async_iface
      ->SetConfigured({{
          .configured = false,
          .speed = fdescriptor::UsbSpeed::kHigh,
      }})
      .ThenExactlyOnce([&](auto& result) {
        auto done = fit::defer([&]() { unconfigure_done = true; });
        EXPECT_TRUE(result.is_ok());
        driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
          disconnected_on_unconfigure = env.fake_dev_->disconnected_endpoints();
        });
      });
  WaitForState(State::kStoppingForReconnect);
  driver_test_.runtime().RunUntil([&]() {
    size_t disabled_count = 0;
    driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
      disabled_count = env.fake_dev_->disabled_endpoints().size();
    });
    return disabled_count == 2u;
  });

  // Complete the first DisableEndpoint call so only one final reply remains; then pause the driver
  // dispatcher so that final DisableEndpoint reply queues ahead of the UsbAdbImpl peer-closed
  // notification, forcing CheckUsbStopComplete() to retire the peer-closed binding before
  // OnAdbClientUnbound() runs.
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->ReleaseOneDisableEndpoint(); });
  driver_test_.runtime().RunUntil([&]() {
    uint32_t pending = 0;
    driver_test_.RunInDriverContext(
        [&](UsbAdbDevice& dev) { pending = UsbAdbTestHelper::PendingDisableEndpoints(dev); });
    return pending == 1u;
  });
  {
    libsync::Completion gate_entered;
    libsync::Completion gate_release;
    libsync::Completion gate_exited;
    driver_test_.RunInDriverContext([&](UsbAdbDevice& dev) {
      ASSERT_EQ(async::PostTask(UsbAdbTestHelper::dispatcher(dev),
                                [&] {
                                  gate_entered.Signal();
                                  gate_release.Wait();
                                  gate_exited.Signal();
                                }),
                ZX_OK);
    });
    auto unblock = fit::defer([&] {
      gate_release.Signal();
      gate_exited.Wait();
    });
    gate_entered.Wait();

    driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
      env.fake_dev_->set_hold_disable_endpoint(false);
      env.fake_dev_->ReleaseDisableEndpoints();
    });
    clients.adb.reset();
  }

  driver_test_.runtime().RunUntil([&]() { return unconfigure_done.load(); });
  WaitForState(State::kAwaitingUsbConnection);
  std::vector<uint8_t> expected = {kBulkOutEp, kBulkInEp};
  EXPECT_EQ(disconnected_on_unconfigure, expected);
  driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
    EXPECT_EQ(env.fake_dev_->disconnected_endpoints(), expected);
  });
  WaitEndpointsClosed(clients.bulk_out.channel(), clients.bulk_in.channel());

  clients = {};
  async_iface = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StartAdbRetriesAfterDisconnectAndRollbackFailures) {
  ExternalAdbClients clients1 = StartExternalAdb();

  // Fail bulk IN disconnect during StopAdb() so bulk IN remains bound in the function driver.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->clear_endpoint_ops();
    env.fake_dev_->set_fail_disconnect_endpoint_addr(kBulkInEp, ZX_ERR_IO);
  });
  auto stop_res = client_->StopAdb();
  ASSERT_TRUE(stop_res.ok());
  EXPECT_TRUE(stop_res->is_ok());

  // Retrying external StartAdb() disconnects only the still-connected bulk IN before connecting.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->clear_endpoint_ops();
    env.fake_dev_->set_fail_disconnect_endpoint_addr(std::nullopt);
  });
  ExternalAdbClients clients2 = StartExternalAdb();
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    std::vector<AdbFakeUsb::EndpointOp> expected = {
        {AdbFakeUsb::EndpointOpKind::kDisconnect, kBulkInEp},
        {AdbFakeUsb::EndpointOpKind::kConnect, kBulkOutEp},
        {AdbFakeUsb::EndpointOpKind::kConnect, kBulkInEp},
    };
    EXPECT_EQ(env.fake_dev_->endpoint_ops(), expected);
  });

  auto stop_res2 = client_->StopAdb();
  ASSERT_TRUE(stop_res2.ok());
  EXPECT_TRUE(stop_res2->is_ok());

  // Fail bulk IN connect AND fail bulk OUT rollback disconnect so bulk OUT stays connected.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->clear_endpoint_ops();
    env.fake_dev_->set_fail_connect_to_endpoint_addr(kBulkInEp, ZX_ERR_NO_RESOURCES);
    env.fake_dev_->set_fail_disconnect_endpoint_addr(kBulkOutEp, ZX_ERR_IO);
  });
  {
    auto [adb_client, adb_server] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
    auto [out_client, out_server] =
        fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    auto [in_client, in_server] =
        fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    auto res =
        client_->StartAdb(std::move(adb_server), std::move(out_server), std::move(in_server));
    ASSERT_TRUE(res.ok());
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), ZX_ERR_NO_RESOURCES);
  }

  // Retrying disconnects the still-connected bulk OUT before reconnecting both endpoints.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->clear_endpoint_ops();
    env.fake_dev_->set_fail_connect_to_endpoint_addr(std::nullopt);
    env.fake_dev_->set_fail_disconnect_endpoint_addr(std::nullopt);
  });
  ExternalAdbClients clients3 = StartExternalAdb();
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    std::vector<AdbFakeUsb::EndpointOp> expected = {
        {AdbFakeUsb::EndpointOpKind::kDisconnect, kBulkOutEp},
        {AdbFakeUsb::EndpointOpKind::kConnect, kBulkOutEp},
        {AdbFakeUsb::EndpointOpKind::kConnect, kBulkInEp},
    };
    EXPECT_EQ(env.fake_dev_->endpoint_ops(), expected);
  });

  clients1 = {};
  clients2 = {};
  clients3 = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StartAdbRejectsPeerClosedExternalEndpointsWithoutHandoff) {
  EnableUsb();

  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->clear_endpoint_ops(); });

  // Peer-closed bulk_out while online fails with ZX_ERR_CANCELED without bouncing USB or handing
  // off internal endpoints.
  {
    auto [adb_client, adb_server] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
    auto [out_client, out_server] =
        fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    auto [in_client, in_server] =
        fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    out_client.reset();
    auto res =
        client_->StartAdb(std::move(adb_server), std::move(out_server), std::move(in_server));
    ASSERT_TRUE(res.ok());
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), ZX_ERR_CANCELED);
  }

  // Peer-closed bulk_in while online likewise fails cleanly.
  {
    auto [adb_client, adb_server] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
    auto [out_client, out_server] =
        fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    auto [in_client, in_server] =
        fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    in_client.reset();
    auto res =
        client_->StartAdb(std::move(adb_server), std::move(out_server), std::move(in_server));
    ASSERT_TRUE(res.ok());
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), ZX_ERR_CANCELED);
  }

  WaitForState(State::kOnline);
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    EXPECT_EQ(env.fake_dev_->deconfigure_count(), 0u);
    EXPECT_TRUE(env.fake_dev_->endpoint_ops().empty());
  });

  // Bring USB offline and verify peer-closed endpoint rejection in CompleteStartAdb as well.
  ASSERT_TRUE(iface_client_
                  ->SetConfigured({{
                      .configured = false,
                      .speed = fdescriptor::UsbSpeed::kHigh,
                  }})
                  .is_ok());
  WaitForState(State::kAwaitingUsbConnection);
  {
    auto [adb_client, adb_server] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
    auto [out_client, out_server] =
        fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    auto [in_client, in_server] =
        fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    in_client.reset();
    auto res =
        client_->StartAdb(std::move(adb_server), std::move(out_server), std::move(in_server));
    ASSERT_TRUE(res.ok());
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), ZX_ERR_CANCELED);
  }
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_TRUE(env.fake_dev_->endpoint_ops().empty()); });

  // Internal endpoints remain intact so a legacy StartAdb still succeeds.
  {
    auto [adb_client, adb_server] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
    auto legacy_res = client_->StartAdb(std::move(adb_server), {}, {});
    ASSERT_TRUE(legacy_res.ok());
    EXPECT_TRUE(legacy_res->is_ok());
  }

  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

}  // namespace usb_adb_function
