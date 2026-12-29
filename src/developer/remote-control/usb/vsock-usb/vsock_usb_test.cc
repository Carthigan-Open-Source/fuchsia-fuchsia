// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "vsock_usb.h"

#include <fidl/fuchsia.hardware.usb.function/cpp/fidl.h>
#include <fidl/fuchsia.hardware.vsockbridge/cpp/wire.h>
#include <lib/driver/compat/cpp/device_server.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/fidl/cpp/wire/channel.h>
#include <lib/fit/function.h>
#include <lib/inspect/testing/cpp/inspect.h>
#include <lib/zx/result.h>
#include <lib/zx/socket.h>
#include <lib/zx/time.h>
#include <lib/zx/vmo.h>
#include <zircon/assert.h>
#include <zircon/compiler.h>
#include <zircon/status.h>

#include <algorithm>
#include <atomic>
#include <cstdint>
#include <deque>
#include <iterator>
#include <memory>
#include <optional>
#include <queue>
#include <string_view>
#include <unordered_map>
#include <utility>
#include <vector>

#include <fbl/auto_lock.h>
#include <fbl/mutex.h>
#include <gtest/gtest.h>
#include <usb-inspect/usb-inspect-test-helper.h>

#include "src/devices/usb/lib/usb-endpoint/testing/fake-usb-endpoint-server.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

// NOLINTBEGIN(misc-use-anonymous-namespace)
// NOLINTBEGIN(readability-convert-member-functions-to-static)
// NOLINTBEGIN(readability-container-data-pointer)

class VsockUsbTestHelper {
 public:
  static zx_status_t UnconfigureEndpoints(VsockUsb& driver) {
    return driver.UnconfigureEndpoints();
  }

  static void Shutdown(VsockUsb& driver, fit::function<void()> callback) {
    driver.Shutdown(std::move(callback));
  }

  static bool Online(VsockUsb& driver) { return driver.Online(); }

  static size_t RxInFlightCount(VsockUsb& driver) { return driver.bulk_out_ep_.GetInFlightCount(); }

  static uint64_t FailedRxBytes(VsockUsb& driver) {
    return driver.bulk_out_inspect_.failed_bytes_rx_val();
  }

  static bool CancelAllCompleted(VsockUsb& driver) {
    return driver.bulk_out_cancelled_ && driver.bulk_in_cancelled_ && !driver.HasPendingRequests();
  }

  static size_t SocketTxThreshold(VsockUsb& driver) {
    auto* state = std::get_if<VsockUsb::Running>(&driver.state_);
    ZX_ASSERT(state != nullptr);
    size_t threshold = 0;
    ZX_ASSERT(state->socket()->get_property(ZX_PROP_SOCKET_TX_THRESHOLD, &threshold,
                                            sizeof(threshold)) == ZX_OK);
    return threshold;
  }

  static bool WritesWaitingAndParked(VsockUsb& driver) {
    auto* state = std::get_if<VsockUsb::Running>(&driver.state_);
    return state != nullptr && state->WritesWaiting() && state->write_waiter()->is_pending();
  }

  static zx_signals_t SocketSignals(VsockUsb& driver) {
    auto* state = std::get_if<VsockUsb::Running>(&driver.state_);
    ZX_ASSERT(state != nullptr);
    zx_signals_t observed = 0;
    zx_status_t status = state->socket()->wait_one(ZX_SOCKET_WRITABLE | ZX_SOCKET_WRITE_THRESHOLD,
                                                   zx::time::infinite_past(), &observed);
    ZX_ASSERT(status == ZX_OK || status == ZX_ERR_TIMED_OUT);
    return observed;
  }
};

static constexpr uint8_t kBulkOutEndpoint = 1;
static constexpr uint8_t kBulkInEndpoint = 2;
static constexpr uint8_t kInterfaceNum = 1;

// A fake endpoint that allows for more complex behaviour in responding to completion requests
// by requiring that there be outstanding requests when you attempt to fulfill them.
class FakeEndpoint : public fake_usb_endpoint::FakeEndpoint {
 public:
  ~FakeEndpoint() override {
    fbl::AutoLock _(&lock_);
    EXPECT_TRUE(requests_.empty());
  }

  void Connect(async_dispatcher_t* dispatcher,
               fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> server) override {
    fbl::AutoLock _(&lock_);
    binding_ref_.emplace(fidl::BindServer(dispatcher, std::move(server), this));
  }

  void SetEnabled(bool enabled) {
    fbl::AutoLock _(&lock_);
    enabled_ = enabled;
  }

  void set_supports_scatter_gather(bool supports) {
    fbl::AutoLock _(&lock_);
    supports_scatter_gather_ = supports;
  }

  void set_get_info_error(std::optional<zx_status_t> status) {
    fbl::AutoLock _(&lock_);
    get_info_error_ = status;
  }

  void GetInfo(GetInfoCompleter::Sync& completer) override {
    fbl::AutoLock _(&lock_);
    if (get_info_error_.has_value()) {
      completer.Reply(fit::error(*get_info_error_));
      return;
    }
    fuchsia_hardware_usb_endpoint::BulkEndpointInfo bulk;
    bulk.supports_scatter_gather(supports_scatter_gather_);
    completer.Reply(fit::ok(fuchsia_hardware_usb_endpoint::EndpointInfo::WithBulk(bulk)));
  }

  std::vector<uint64_t> registered_vmo_sizes() {
    fbl::AutoLock _(&lock_);
    return registered_vmo_sizes_;
  }

  // QueueRequests: adds requests to a queue, which will be replied to when RequestComplete() is
  // called.
  void QueueRequests(QueueRequestsRequest& request,
                     QueueRequestsCompleter::Sync& completer) override {
    FDF_LOG(DEBUG, "QueueRequests");
    std::optional<fidl::ServerBindingRef<fuchsia_hardware_usb_endpoint::Endpoint>> binding;
    std::vector<fuchsia_hardware_usb_request::Request> reqs_to_cancel;
    {
      fbl::AutoLock _(&lock_);
      if (!enabled_) {
        FDF_LOG(WARNING, "QueueRequests: endpoint is disabled, immediately canceling %zu requests",
                request.req().size());
        reqs_to_cancel.swap(request.req());
        binding = binding_ref_;
      } else {
        // Add request to queue.
        requests_.insert(requests_.end(), std::make_move_iterator(request.req().begin()),
                         std::make_move_iterator(request.req().end()));
      }
    }
    if (!reqs_to_cancel.empty()) {
      if (!binding.has_value()) {
        ADD_FAILURE()
            << "QueueRequests: endpoint disabled with requests to cancel but no active binding";
        return;
      }
      std::vector<fuchsia_hardware_usb_endpoint::Completion> completions;
      completions.reserve(reqs_to_cancel.size());
      for (auto& req : reqs_to_cancel) {
        fuchsia_hardware_usb_endpoint::Completion completion;
        completion.request(std::move(req));
        completion.status(ZX_ERR_CANCELED);
        completion.transfer_size(0);
        completions.push_back(std::move(completion));
      }
      auto event_result = fidl::SendEvent(*binding)->OnCompletion(std::move(completions));
      EXPECT_TRUE(event_result.is_ok() || event_result.error_value().status() == ZX_ERR_PEER_CLOSED)
          << "SendEvent failed: " << zx_status_get_string(event_result.error_value().status());
    }
  }

  void CancelAll(CancelAllCompleter::Sync& completer) override {
    {
      fbl::AutoLock _(&lock_);
      if (defer_cancel_all_) {
        deferred_cancel_completers_.push_back(completer.ToAsync());
        return;
      }
    }
    CompleteCancelAll(completer.ToAsync());
  }

  void set_defer_cancel_all(bool defer) {
    fbl::AutoLock _(&lock_);
    defer_cancel_all_ = defer;
  }

  bool has_deferred_cancel_all() {
    fbl::AutoLock _(&lock_);
    return !deferred_cancel_completers_.empty();
  }

  void ReleaseDeferredCancelAll() {
    std::vector<CancelAllCompleter::Async> completers;
    {
      fbl::AutoLock _(&lock_);
      defer_cancel_all_ = false;
      completers.swap(deferred_cancel_completers_);
    }
    for (auto& completer : completers) {
      CompleteCancelAll(std::move(completer));
    }
  }

  void CompleteCancelAll(CancelAllCompleter::Async completer) {
    std::optional<zx_status_t> cancel_status;
    std::deque<fuchsia_hardware_usb_request::Request> reqs_to_cancel;
    std::optional<fidl::ServerBindingRef<fuchsia_hardware_usb_endpoint::Endpoint>> binding;
    {
      fbl::AutoLock _(&lock_);
      cancel_status = cancel_all_status_;
      reqs_to_cancel.swap(requests_);
      binding = binding_ref_;
    }
    if (!reqs_to_cancel.empty()) {
      if (!binding.has_value()) {
        ADD_FAILURE() << "CancelAll: endpoint has requests to cancel but no active binding";
      } else {
        std::vector<fuchsia_hardware_usb_endpoint::Completion> completions;
        completions.reserve(reqs_to_cancel.size());
        for (auto& req : reqs_to_cancel) {
          fuchsia_hardware_usb_endpoint::Completion completion;
          completion.request(std::move(req));
          completion.status(ZX_ERR_CANCELED);
          completion.transfer_size(0);
          completions.push_back(std::move(completion));
        }
        auto event_result = fidl::SendEvent(*binding)->OnCompletion(std::move(completions));
        EXPECT_TRUE(event_result.is_ok() ||
                    event_result.error_value().status() == ZX_ERR_PEER_CLOSED)
            << "SendEvent failed: " << zx_status_get_string(event_result.error_value().status());
      }
    }
    if (cancel_status.has_value()) {
      completer.Reply(fit::error(*cancel_status));
      return;
    }
    completer.Reply(fit::ok());
  }

  void set_cancel_all_status(std::optional<zx_status_t> status) {
    fbl::AutoLock _(&lock_);
    ZX_ASSERT_MSG(!status.has_value() || *status != ZX_OK,
                  "cancel_all_status cannot be set to ZX_OK");
    cancel_all_status_ = status;
  }

  size_t pending_request_count() {
    fbl::AutoLock _(&lock_);
    return requests_.size();
  }

  std::vector<size_t> pending_request_sizes() {
    fbl::AutoLock _(&lock_);
    std::vector<size_t> sizes;
    sizes.reserve(requests_.size());
    for (const auto& req : requests_) {
      if (req.data().has_value() && !req.data()->empty()) {
        sizes.push_back(req.data()->front().size().value_or(0));
      } else {
        sizes.push_back(0);
      }
    }
    return sizes;
  }

  // Non-blocking atomic request poll for assertions.
  std::optional<fuchsia_hardware_usb_request::Request> PopNextRequest() {
    fbl::AutoLock _(&lock_);
    if (requests_.empty()) {
      return std::nullopt;
    }
    auto next_request = std::move(requests_.front());
    requests_.pop_front();
    return next_request;
  }

  void SendRequestComplete(fuchsia_hardware_usb_request::Request request, zx_status_t status,
                           size_t actual) {
    std::optional<fidl::ServerBindingRef<fuchsia_hardware_usb_endpoint::Endpoint>> binding;
    {
      fbl::AutoLock _(&lock_);
      binding = binding_ref_;
    }
    if (!binding.has_value()) {
      ADD_FAILURE() << "SendRequestComplete called without active binding";
      return;
    }
    fuchsia_hardware_usb_endpoint::Completion completion;
    completion.request(std::move(request));
    completion.status(status);
    completion.transfer_size(actual);
    std::vector<fuchsia_hardware_usb_endpoint::Completion> completions;
    completions.push_back(std::move(completion));
    auto event_result = fidl::SendEvent(*binding)->OnCompletion(std::move(completions));
    EXPECT_TRUE(event_result.is_ok() || event_result.error_value().status() == ZX_ERR_PEER_CLOSED)
        << "SendEvent failed: " << zx_status_get_string(event_result.error_value().status());
  }

  // RegisterVmos: stores the vmo mapping
  void RegisterVmos(RegisterVmosRequest& request, RegisterVmosCompleter::Sync& completer) override {
    fbl::AutoLock lock(&lock_);
    std::vector<fuchsia_hardware_usb_endpoint::VmoHandle> ret;
    const size_t limit = register_vmo_limit_.value_or(request.vmo_ids().size());
    for (const auto& vmo_id : request.vmo_ids()) {
      if (ret.size() >= limit) {
        break;
      }
      if (!vmo_id.id().has_value() || !vmo_id.size().has_value()) {
        ADD_FAILURE() << "RegisterVmos received VmoId without id or size";
        continue;
      }
      zx::vmo vmo;
      auto status = zx::vmo::create(*vmo_id.size(), 0, &vmo);
      if (status != ZX_OK) {
        ADD_FAILURE() << "RegisterVmos failed to create VMO for id " << *vmo_id.id() << ": "
                      << zx_status_get_string(status);
        continue;
      }
      zx::vmo dup_vmo;
      zx_status_t dup_status = vmo.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup_vmo);
      EXPECT_EQ(dup_status, ZX_OK);
      if (dup_status != ZX_OK) {
        ADD_FAILURE() << "RegisterVmos failed to duplicate VMO: "
                      << zx_status_get_string(dup_status);
        continue;
      }
      vmos_.emplace(*vmo_id.id(), std::move(dup_vmo));
      registered_vmo_sizes_.push_back(*vmo_id.size());
      ret.emplace_back(std::move(
          fuchsia_hardware_usb_endpoint::VmoHandle().id(*vmo_id.id()).vmo(std::move(vmo))));
    }
    completer.Reply(std::move(ret));
  }
  // UnregisterVmos: stores the vmo mapping
  void UnregisterVmos(UnregisterVmosRequest& request,
                      UnregisterVmosCompleter::Sync& completer) override {
    fbl::AutoLock lock(&lock_);
    for (const auto& vmo_id : request.vmo_ids()) {
      vmos_.erase(vmo_id);
    }
    completer.Reply({{}, {}});
  }

  size_t registered_vmo_count() override {
    fbl::AutoLock lock(&lock_);
    return vmos_.size();
  }

  void set_register_vmo_limit(std::optional<size_t> limit) {
    fbl::AutoLock lock(&lock_);
    register_vmo_limit_ = limit;
  }

  [[nodiscard]] bool WithVmo(uint64_t vmo_id, fit::function<void(zx::vmo&)> cb) {
    ZX_ASSERT(cb != nullptr);
    fbl::AutoLock lock(&lock_);
    auto vmo = vmos_.find(vmo_id);
    if (vmo == vmos_.end()) {
      ADD_FAILURE() << "VMO ID " << vmo_id << " not found in registered VMOs";
      return false;
    }
    cb(vmo->second);
    return true;
  }

 private:
  fbl::Mutex lock_;
  std::optional<fidl::ServerBindingRef<fuchsia_hardware_usb_endpoint::Endpoint>> binding_ref_
      __TA_GUARDED(lock_);
  bool enabled_ __TA_GUARDED(lock_) = true;
  std::deque<fuchsia_hardware_usb_request::Request> requests_ __TA_GUARDED(lock_);
  std::unordered_map<uint64_t, zx::vmo> vmos_ __TA_GUARDED(lock_);
  std::vector<uint64_t> registered_vmo_sizes_ __TA_GUARDED(lock_);
  std::optional<zx_status_t> cancel_all_status_ __TA_GUARDED(lock_);
  bool defer_cancel_all_ __TA_GUARDED(lock_) = false;
  std::vector<CancelAllCompleter::Async> deferred_cancel_completers_ __TA_GUARDED(lock_);
  std::optional<size_t> register_vmo_limit_ __TA_GUARDED(lock_);
  bool supports_scatter_gather_ __TA_GUARDED(lock_) = false;
  std::optional<zx_status_t> get_info_error_ __TA_GUARDED(lock_);
};

class TestCallback : public fidl::WireServer<fuchsia_hardware_vsockbridge::Callback> {
 public:
  TestCallback(async_dispatcher_t* dispatcher,
               fidl::ServerEnd<fuchsia_hardware_vsockbridge::Callback> server_end,
               size_t expected_calls)
      : expected_calls_(expected_calls) {
    binding_.emplace(dispatcher, std::move(server_end), this, fidl::kIgnoreBindingClosure);
  }

  ~TestCallback() override {
    // Unbind and destroy the FIDL server binding first so no further messages
    // can arrive or be dispatched while checking test expectations.
    binding_.reset();

    size_t actual_calls;
    {
      fbl::AutoLock _(&lock_);
      actual_calls = actual_calls_;
    }
    FDF_LOG(DEBUG, "Destroying TestCallback %zu==%zu", expected_calls_, actual_calls);
    EXPECT_EQ(actual_calls, expected_calls_);
  }

  void NewLink(::fuchsia_hardware_vsockbridge::wire::CallbackNewLinkRequest* request,
               NewLinkCompleter::Sync& completer) override {
    size_t calls;
    {
      fbl::AutoLock _(&lock_);
      actual_calls_++;
      calls = actual_calls_;
      last_mtu_ = request->mtu;
      last_link_id_ = request->link_id;
      sockets_.push_back(std::move(request->socket));
    }
    FDF_LOG(DEBUG, "calling callback %zu (link_id=%lu, mtu=%u)", calls, request->link_id,
            request->mtu);
    completer.Reply();
  }

  uint32_t last_mtu() {
    fbl::AutoLock _(&lock_);
    return last_mtu_;
  }

  uint64_t last_link_id() {
    fbl::AutoLock _(&lock_);
    return last_link_id_;
  }

  // Non-blocking atomic socket poll.
  std::optional<zx::socket> PopSocket() {
    fbl::AutoLock _(&lock_);
    if (sockets_.empty()) {
      return std::nullopt;
    }
    auto sock = std::move(sockets_.front());
    sockets_.pop_front();
    return sock;
  }

  // Waits until a socket is received by driving the runtime dispatcher.
  zx::socket WaitForSocket(fdf_testing::DriverRuntime& runtime) {
    std::optional<zx::socket> sock;
    runtime.RunUntil([&]() {
      sock = PopSocket();
      return sock.has_value();
    });
    return std::move(*sock);
  }

 private:
  fbl::Mutex lock_;
  size_t expected_calls_;
  size_t actual_calls_ __TA_GUARDED(lock_) = 0;
  uint32_t last_mtu_ __TA_GUARDED(lock_) = 0;
  uint64_t last_link_id_ __TA_GUARDED(lock_) = 0;
  std::deque<zx::socket> sockets_ __TA_GUARDED(lock_);
  std::optional<fidl::ServerBinding<fuchsia_hardware_vsockbridge::Callback>> binding_;

  TestCallback(const TestCallback&) = delete;
  TestCallback& operator=(const TestCallback&) = delete;
};

class FakeUsb
    : public fake_usb_endpoint::FakeUsbFidlProvider<fuchsia_hardware_usb_function::UsbFunction,
                                                    FakeEndpoint> {
 public:
  using Base = fake_usb_endpoint::FakeUsbFidlProvider<fuchsia_hardware_usb_function::UsbFunction,
                                                      FakeEndpoint>;
  using Base::Base;

  ~FakeUsb() override {
    fbl::AutoLock _(&lock_);
    EXPECT_TRUE(expect_configure_ep_.empty());
    EXPECT_TRUE(expect_disable_ep_.empty());
  }

  void Configure(
      fidl::Request<fuchsia_hardware_usb_function::UsbFunction::Configure>& request,
      fidl::internal::NaturalCompleter<fuchsia_hardware_usb_function::UsbFunction::Configure>::Sync&
          completer) override {
    {
      fbl::AutoLock _(&lock_);
      interface_ = std::move(request.iface());
    }
    completer.Reply(fit::ok());
  }

  void AllocResources(
      fidl::Request<fuchsia_hardware_usb_function::UsbFunction::AllocResources>& request,
      fidl::internal::NaturalCompleter<
          fuchsia_hardware_usb_function::UsbFunction::AllocResources>::Sync& completer) override {
    if (request.endpoints().size() != 2u || request.interface_count() != 1u ||
        request.strings().size() != 1u) {
      ADD_FAILURE() << "AllocResources received unexpected parameters: endpoints="
                    << request.endpoints().size() << ", interfaces=" << request.interface_count()
                    << ", strings=" << request.strings().size();
      completer.Reply(fit::error(ZX_ERR_INVALID_ARGS));
      return;
    }
    fuchsia_hardware_usb_function::UsbFunctionAllocResourcesResponse response;
    response.interface_nums() = {kInterfaceNum};
    response.endpoint_addrs() = {kBulkOutEndpoint, kBulkInEndpoint};
    response.string_indices() = {1};
    for (size_t i = 0; i < 2; i++) {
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
    bool should_fail = false;
    {
      fbl::AutoLock _(&lock_);
      if (expect_configure_ep_.empty()) {
        ADD_FAILURE() << "received ConfigureEndpoint "
                      << static_cast<uint32_t>(request.endpoint_address())
                      << " without expectation";
        completer.Reply(fit::error(ZX_ERR_BAD_STATE));
        return;
      }
      EXPECT_EQ(request.endpoint_address(), expect_configure_ep_.front());
      // Always pop the consumed call expectation: ~FakeUsb() asserts that all
      // expected ConfigureEndpoint calls were made, and a failed ConfigureEndpoints()
      // rolls back kBulkInEndpoint so any subsequent retry starts again at kBulkInEndpoint.
      expect_configure_ep_.pop();
      should_fail =
          fail_configure_ep_.has_value() && *fail_configure_ep_ == request.endpoint_address();
    }
    if (should_fail) {
      completer.Reply(fit::error(ZX_ERR_IO));
      return;
    }
    fake_endpoint(request.endpoint_address()).SetEnabled(true);
    completer.Reply(fit::ok());
  }

  void set_fail_configure_ep(std::optional<uint8_t> ep_addr) {
    fbl::AutoLock _(&lock_);
    fail_configure_ep_ = ep_addr;
  }

  void DisableEndpoint(
      fidl::Request<fuchsia_hardware_usb_function::UsbFunction::DisableEndpoint>& request,
      fidl::internal::NaturalCompleter<
          fuchsia_hardware_usb_function::UsbFunction::DisableEndpoint>::Sync& completer) override {
    bool has_expectation = false;
    std::optional<zx_status_t> status;
    {
      fbl::AutoLock _(&lock_);
      status = disable_ep_status_;
      if (expect_disable_ep_.empty()) {
        ADD_FAILURE() << "received DisableEndpoint "
                      << static_cast<uint32_t>(request.endpoint_address())
                      << " without expectation";
      } else {
        has_expectation = true;
        EXPECT_EQ(request.endpoint_address(), expect_disable_ep_.front());
        expect_disable_ep_.pop();
      }
    }
    if (!has_expectation) {
      completer.Reply(fit::error(ZX_ERR_BAD_STATE));
      return;
    }
    if (status.has_value() && *status != ZX_OK) {
      completer.Reply(fit::error(*status));
      return;
    }

    auto& ep = fake_endpoint(request.endpoint_address());
    ep.SetEnabled(false);
    completer.Reply(fit::ok());
  }

  void ExpectConfigureEndpoint(uint8_t endpoint_address) {
    fbl::AutoLock _(&lock_);
    expect_configure_ep_.push(endpoint_address);
  }

  void ExpectDisableEndpoint(uint8_t endpoint_address) {
    fbl::AutoLock _(&lock_);
    expect_disable_ep_.push(endpoint_address);
  }

  void set_disable_ep_status(std::optional<zx_status_t> status) {
    fbl::AutoLock _(&lock_);
    ZX_ASSERT_MSG(!status.has_value() || *status != ZX_OK,
                  "disable_ep_status cannot be set to ZX_OK");
    disable_ep_status_ = status;
  }

  fidl::ClientEnd<fuchsia_hardware_usb_function::UsbFunctionInterface> TakeInterface() {
    fbl::AutoLock _(&lock_);
    return std::move(interface_);
  }

 private:
  fbl::Mutex lock_;
  std::optional<zx_status_t> disable_ep_status_ __TA_GUARDED(lock_);
  std::queue<uint8_t> expect_configure_ep_ __TA_GUARDED(lock_);
  std::queue<uint8_t> expect_disable_ep_ __TA_GUARDED(lock_);
  std::optional<uint8_t> fail_configure_ep_ __TA_GUARDED(lock_);
  fidl::ClientEnd<fuchsia_hardware_usb_function::UsbFunctionInterface> interface_
      __TA_GUARDED(lock_);
};

class VsockUsbEnvironment : public fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    dispatcher_ = fdf::Dispatcher::GetCurrent()->async_dispatcher();
    device_server_.Initialize("default");
    if (auto res = device_server_.Serve(dispatcher_, &to_driver_vfs); res != ZX_OK) {
      return zx::error(res);
    }
    fake_usb_ = std::make_unique<FakeUsb>(dispatcher_);
    fake_usb_->fake_endpoint(kBulkOutEndpoint).set_supports_scatter_gather(out_supports_sg_);
    fake_usb_->fake_endpoint(kBulkInEndpoint).set_supports_scatter_gather(in_supports_sg_);
    fake_usb_->fake_endpoint(kBulkOutEndpoint).set_get_info_error(out_get_info_error_);
    fake_usb_->fake_endpoint(kBulkInEndpoint).set_get_info_error(in_get_info_error_);
    fuchsia_hardware_usb_function::UsbFunctionService::InstanceHandler handler({
        .device = usb_function_bindings_.CreateHandler(
            fake_usb_.get(), fdf::Dispatcher::GetCurrent()->async_dispatcher(),
            fidl::kIgnoreBindingClosure),
    });
    auto result = to_driver_vfs.AddService<fuchsia_hardware_usb_function::UsbFunctionService>(
        std::move(handler));
    if (result.is_error()) {
      return result.take_error();
    }

    return zx::ok();
  }

  async_dispatcher_t* dispatcher_;
  compat::DeviceServer device_server_;
  std::unique_ptr<FakeUsb> fake_usb_;
  fidl::ServerBindingGroup<fuchsia_hardware_usb_function::UsbFunction> usb_function_bindings_;
  bool out_supports_sg_ = false;
  bool in_supports_sg_ = false;
  std::optional<zx_status_t> out_get_info_error_;
  std::optional<zx_status_t> in_get_info_error_;
};

class VsockUsbTestConfig final {
 public:
  using DriverType = VsockUsb;
  using EnvironmentType = VsockUsbEnvironment;
};

class VsockUsbTest : public ::testing::Test {
 public:
  [[nodiscard]] zx::socket WaitForSocket(TestCallback& callback) {
    return callback.WaitForSocket(driver_test().runtime());
  }

  [[nodiscard]] std::optional<fuchsia_hardware_usb_request::Request> WaitForRequestOn(
      uint8_t endpoint) {
    FDF_LOG(DEBUG, "Waiting for request on endpoint %d", endpoint);
    std::optional<fuchsia_hardware_usb_request::Request> request;
    driver_test().runtime().RunUntil([&]() {
      driver_test().RunInEnvironmentTypeContext([&](VsockUsbEnvironment& env) {
        auto& ep = env.fake_usb_->fake_endpoint(endpoint);
        request = ep.PopNextRequest();
      });
      return request.has_value();
    });
    return request;
  }

  [[nodiscard]] bool CompleteMockUsbOutRequest(fuchsia_hardware_usb_request::Request request,
                                               uint8_t endpoint, const uint8_t* tx, size_t size,
                                               zx_status_t status) {
    ZX_ASSERT_MSG(tx != nullptr || size == 0, "tx must be non-null when size > 0");
    bool ok = true;
    driver_test().RunInEnvironmentTypeContext([&](VsockUsbEnvironment& env) {
      auto& out_ep = env.fake_usb_->fake_endpoint(endpoint);
      auto& data = request.data();
      if (!data.has_value() || data->size() != 1u) {
        ADD_FAILURE() << "Request data buffer missing or invalid";
        out_ep.SendRequestComplete(std::move(request), ZX_ERR_INTERNAL, 0);
        ok = false;
        return;
      }
      if (!data->front().vmo_id().has_value()) {
        ADD_FAILURE() << "Buffer vmo_id is missing";
        out_ep.SendRequestComplete(std::move(request), ZX_ERR_INTERNAL, 0);
        ok = false;
        return;
      }
      auto vmo_id = data->front().vmo_id().value();
      if (tx != nullptr && size > 0) {
        size_t offset = data->front().offset().value_or(0);
        if (!out_ep.WithVmo(vmo_id, [&](zx::vmo& vmo) {
              zx_status_t write_status = vmo.write(tx, offset, size);
              if (write_status != ZX_OK) {
                ADD_FAILURE() << "VMO write failed: " << zx_status_get_string(write_status);
                ok = false;
              }
            })) {
          out_ep.SendRequestComplete(std::move(request), ZX_ERR_INTERNAL, 0);
          ok = false;
          return;
        }
      }
      if (!ok) {
        out_ep.SendRequestComplete(std::move(request), ZX_ERR_INTERNAL, 0);
        return;
      }
      if (status == ZX_OK) {
        EXPECT_LE(size, data->front().size().value_or(0));
      }
      out_ep.SendRequestComplete(std::move(request), status, size);
    });
    return ok;
  }

  [[nodiscard]] bool ExecuteMockUsbOutTransaction(uint8_t endpoint, const uint8_t* tx,
                                                  size_t size) {
    ZX_ASSERT_MSG(tx != nullptr || size == 0, "tx must be non-null when size > 0");
    auto request = WaitForRequestOn(endpoint);
    if (!request.has_value()) {
      return false;
    }
    return CompleteMockUsbOutRequest(std::move(*request), endpoint, tx, size, ZX_OK);
  }

  [[nodiscard]] bool ExecuteMockUsbInTransaction(uint8_t endpoint, std::vector<uint8_t>* out_data) {
    ZX_ASSERT(out_data != nullptr);
    auto request = WaitForRequestOn(endpoint);
    if (!request.has_value()) {
      return false;
    }
    bool ok = true;
    driver_test().RunInEnvironmentTypeContext([&](VsockUsbEnvironment& env) {
      auto& in_ep = env.fake_usb_->fake_endpoint(endpoint);
      auto& data = request->data();
      if (!data.has_value() || data->size() != 1u) {
        ADD_FAILURE() << "Request data buffer missing or invalid";
        in_ep.SendRequestComplete(std::move(*request), ZX_ERR_INTERNAL, 0);
        ok = false;
        return;
      }
      if (!data->front().vmo_id().has_value()) {
        ADD_FAILURE() << "Buffer vmo_id is missing";
        in_ep.SendRequestComplete(std::move(*request), ZX_ERR_INTERNAL, 0);
        ok = false;
        return;
      }
      if (!data->front().size().has_value()) {
        ADD_FAILURE() << "Buffer region size is missing";
        in_ep.SendRequestComplete(std::move(*request), ZX_ERR_INTERNAL, 0);
        ok = false;
        return;
      }
      uint64_t vmo_id = data->front().vmo_id().value();
      out_data->resize(data->front().size().value());
      EXPECT_EQ(request->short_().value_or(false), out_data->size() < expected_mtu_);
      size_t offset = data->front().offset().value_or(0);
      if (!in_ep.WithVmo(vmo_id, [&](zx::vmo& vmo) {
            zx_status_t read_status = vmo.read(out_data->data(), offset, out_data->size());
            if (read_status != ZX_OK) {
              ADD_FAILURE() << "VMO read failed: " << zx_status_get_string(read_status);
              ok = false;
            }
          })) {
        in_ep.SendRequestComplete(std::move(*request), ZX_ERR_INTERNAL, 0);
        ok = false;
        return;
      }
      if (!ok) {
        in_ep.SendRequestComplete(std::move(*request), ZX_ERR_INTERNAL, 0);
        return;
      }
      in_ep.SendRequestComplete(std::move(*request), ZX_OK, out_data->size());
    });
    return ok;
  }

  [[nodiscard]] bool SendTx(const uint8_t* tx, size_t size) {
    ZX_ASSERT_MSG(tx != nullptr || size == 0, "tx must be non-null when size > 0");
    FDF_LOG(DEBUG, "SendTx(%zu)", size);
    return ExecuteMockUsbOutTransaction(kBulkOutEndpoint, tx, size);
  }

  [[nodiscard]] std::optional<std::vector<uint8_t>> GetRx() {
    std::vector<uint8_t> ret;
    if (!ExecuteMockUsbInTransaction(kBulkInEndpoint, &ret)) {
      return std::nullopt;
    }
    return ret;
  }

  [[nodiscard]] bool GetRxConcatExpect(const uint8_t* data, size_t len) {
    ZX_ASSERT_MSG(data != nullptr || len == 0, "data must be non-null when len > 0");
    FDF_LOG(DEBUG, "GetRxConcatExpect(%zu)", len);
    while (len != 0) {
      auto got = GetRx();
      if (!got.has_value()) {
        FDF_LOG(ERROR, "No value returned from GetRx");
        return false;
      }
      if (got->empty()) {
        FDF_LOG(ERROR, "Received empty packet while expecting %zu bytes", len);
        return false;
      }
      if (got->size() > len) {
        FDF_LOG(ERROR, "returned size %zu was greater than expected %zu", got->size(), len);
        return false;
      }
      if (!std::equal(got->begin(), got->end(), data)) {
        FDF_LOG(ERROR, "returned data did not match expectation");
        return false;
      }
      len -= got->size();
      data += got->size();
    }
    return true;
  }

  [[nodiscard]] bool SocketReadExpect(zx::socket* socket, const uint8_t* data, size_t len) {
    ZX_ASSERT(socket != nullptr);
    ZX_ASSERT_MSG(data != nullptr || len == 0, "data must be non-null when len > 0");
    FDF_LOG(DEBUG, "SocketReadExpect(%zu)", len);
    std::vector<uint8_t> buf(len, 0);

    while (len > 0) {
      FDF_LOG(DEBUG, "reading loop iteration, need %zu bytes still", len);
      zx_signals_t pending;
      size_t actual;
      if (socket->wait_one(ZX_SOCKET_READABLE | ZX_SOCKET_PEER_CLOSED, zx::time::infinite(),
                           &pending) != ZX_OK) {
        return false;
      }
      if ((pending & ZX_SOCKET_READABLE) == 0) {
        return false;
      }
      if (socket->read(0, buf.data(), len, &actual) != ZX_OK) {
        return false;
      }
      if (actual == 0) {
        FDF_LOG(ERROR, "Socket read 0 bytes while %zu bytes expected", len);
        return false;
      }
      if (!std::equal(buf.begin(), buf.begin() + static_cast<ssize_t>(actual), data)) {
        return false;
      }
      len -= actual;
      data += actual;
    }
    return true;
  }

  [[nodiscard]] bool SocketWriteAll(zx::socket* socket, const uint8_t* data, size_t len) {
    ZX_ASSERT(socket != nullptr);
    ZX_ASSERT_MSG(data != nullptr || len == 0, "data must be non-null when len > 0");
    FDF_LOG(DEBUG, "SocketWriteAll(%zu)", len);
    while (len > 0) {
      zx_signals_t pending;
      size_t actual;
      zx_status_t res = socket->wait_one(ZX_SOCKET_WRITABLE | ZX_SOCKET_PEER_CLOSED,
                                         zx::time::infinite(), &pending);
      if (res != ZX_OK) {
        FDF_LOG(ERROR, "error while waiting on socket: %d", res);
        return false;
      }
      if ((pending & ZX_SOCKET_WRITABLE) == 0) {
        FDF_LOG(ERROR, "socket not writeable (%x)", pending);
        return false;
      }
      res = socket->write(0, data, len, &actual);
      if (res != ZX_OK) {
        FDF_LOG(ERROR, "error while writing to socket: %d", res);
        return false;
      }
      if (actual == 0) {
        FDF_LOG(ERROR, "Socket wrote 0 bytes while %zu bytes remaining", len);
        return false;
      }
      FDF_LOG(DEBUG, "wrote %zu bytes to socket", actual);
      len -= actual;
      data += actual;
    }
    return true;
  }

  void StartDriverWithSetup(fit::function<void(VsockUsbEnvironment&)> configure_env = nullptr) {
    if (configure_env) {
      driver_test().RunInEnvironmentTypeContext(std::move(configure_env));
    }
    ASSERT_TRUE(driver_test().StartDriver().is_ok());
    driver_test().RunInEnvironmentTypeContext([this](VsockUsbEnvironment& env) {
      function_client_.Bind(env.fake_usb_->TakeInterface());
    });
    auto device = driver_test().Connect<fuchsia_hardware_vsockbridge::UsbService::Device>();
    ASSERT_TRUE(device.is_ok());
    client_.Bind(std::move(device.value()));
    driver_test().RunInDriverContext([this](VsockUsb& driver) {
      EXPECT_EQ(driver.BulkInAddress(), kBulkInEndpoint);
      EXPECT_EQ(driver.BulkOutAddress(), kBulkOutEndpoint);
      expected_mtu_ = VsockUsb::kDefaultMtu;
    });
    driver_stopped_ = false;
  }

  void SetUp() override { StartDriverWithSetup(); }

  void TearDown() override {
    FDF_LOG(DEBUG, "TearDown start");

    if (!driver_stopped_) {
      zx::result<> result = driver_test().StopDriver();
      ASSERT_TRUE(result.is_ok());
    }
    driver_test().runtime().RunUntilIdle();
    FDF_LOG(DEBUG, "TearDown finished");
  }

  void ConfigureDevice() {
    ExpectConfigureEndpoints();
    fidl::Result result = function_client_->SetConfigured({{
        .configured = true,
        .speed = fdescriptor::UsbSpeed::kHigh,
    }});
    ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
    expected_mtu_ = VsockUsb::kDefaultMtu;
  }

  void SetTransferMtu(uint64_t link_id, size_t mtu) {
    auto res = client_->SetTransferMtu(link_id, static_cast<uint32_t>(mtu));
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_ok()) << zx_status_get_string(res->error_value());
    expected_mtu_ = mtu;
  }

  void SetTransferMtu(size_t mtu) {
    uint64_t link_id = 0;
    driver_test().RunInDriverContext([&](VsockUsb& driver) { link_id = driver.CurrentLinkId(); });
    SetTransferMtu(link_id, mtu);
  }

  void UnconfigureDevice() {
    FDF_LOG(DEBUG, "Unconfiguring device");
    ExpectDisableEndpoints();
    fidl::Result result = function_client_->SetConfigured({{
        .configured = false,
    }});
    ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
  }

  void ResetDevice(std::unique_ptr<TestCallback>& callback) {
    FDF_LOG(DEBUG, "Resetting device via UnconfigureDevice() and ConfigureDevice()");
    UnconfigureDevice();
    driver_test().runtime().RunUntilIdle();
    callback = SetupCallback(1);
    ConfigureDevice();
  }

  void ExpectConfigureEndpoints() {
    driver_test().RunInEnvironmentTypeContext([](VsockUsbEnvironment& env) {
      env.fake_usb_->ExpectConfigureEndpoint(kBulkInEndpoint);
      env.fake_usb_->ExpectConfigureEndpoint(kBulkOutEndpoint);
    });
  }

  void ExpectDisableEndpoints() {
    driver_test().RunInEnvironmentTypeContext([](VsockUsbEnvironment& env) {
      env.fake_usb_->ExpectDisableEndpoint(kBulkOutEndpoint);
      env.fake_usb_->ExpectDisableEndpoint(kBulkInEndpoint);
    });
  }

  std::unique_ptr<TestCallback> SetupCallback(size_t expected_calls) {
    auto callback_obj = SetTestCallback(expected_calls);
    EXPECT_TRUE(callback_obj);
    driver_test().runtime().RunUntilIdle();
    return callback_obj;
  }

  std::unique_ptr<TestCallback> SetTestCallback(size_t expected_calls) const {
    auto dispatcher = fdf::Dispatcher::GetCurrent()->async_dispatcher();
    auto endpoints = fidl::CreateEndpoints<fuchsia_hardware_vsockbridge::Callback>();
    if (!endpoints.is_ok()) {
      return nullptr;
    }
    auto ret =
        std::make_unique<TestCallback>(dispatcher, std::move(endpoints->server), expected_calls);
    if (!client_->SetCallback(std::move(endpoints->client)).ok()) {
      return nullptr;
    }
    return ret;
  }

  fdf_testing::BackgroundDriverTest<VsockUsbTestConfig>& driver_test() { return driver_test_; }
  fdf_testing::BackgroundDriverTest<VsockUsbTestConfig> driver_test_;
  fidl::SyncClient<fuchsia_hardware_usb_function::UsbFunctionInterface> function_client_;
  fidl::WireSyncClient<fuchsia_hardware_vsockbridge::Usb> client_;
  size_t expected_mtu_ = VsockUsb::kDefaultMtu;
  bool driver_stopped_ = false;
};

class VsockUsbDeferredStartTest : public VsockUsbTest {
 public:
  void SetUp() override {}
};

TEST_F(VsockUsbTest, SocketGet) {
  ConfigureDevice();
  auto callback = SetupCallback(1);
  zx::socket sock = WaitForSocket(*callback);
  ASSERT_TRUE(sock.is_valid());
  FDF_LOG(DEBUG, "Callback setup");
  UnconfigureDevice();
}

TEST_F(VsockUsbTest, DataFromTarget) {
  ConfigureDevice();
  auto callback = SetupCallback(1);
  zx::socket socket = WaitForSocket(*callback);
  ASSERT_TRUE(socket.is_valid());

  std::string_view test_data =
      "A basket of biscuits, a basket of mixed biscuits and a biscuit mixer.";
  ASSERT_TRUE(SocketWriteAll(&socket, reinterpret_cast<const uint8_t*>(test_data.data()),
                             test_data.size()));

  ASSERT_TRUE(
      GetRxConcatExpect(reinterpret_cast<const uint8_t*>(test_data.data()), test_data.size()));

  std::string_view test_data_b = "Aluminum, linoleum, magnesium, petroleum.";
  ASSERT_TRUE(SocketWriteAll(&socket, reinterpret_cast<const uint8_t*>(test_data_b.data()),
                             test_data_b.size()));
  ASSERT_TRUE(
      GetRxConcatExpect(reinterpret_cast<const uint8_t*>(test_data_b.data()), test_data_b.size()));
  UnconfigureDevice();
}

TEST_F(VsockUsbTest, DataFromHost) {
  ConfigureDevice();
  auto callback = SetupCallback(1);
  zx::socket socket = WaitForSocket(*callback);
  ASSERT_TRUE(socket.is_valid());

  std::string_view test_data =
      "A basket of biscuits, a basket of mixed biscuits and a biscuit mixer.";
  ASSERT_TRUE(SendTx(reinterpret_cast<const uint8_t*>(test_data.data()), test_data.size()));
  ASSERT_TRUE(SocketReadExpect(&socket, reinterpret_cast<const uint8_t*>(test_data.data()),
                               test_data.size()));

  std::string_view test_data_b = "Aluminum, linoleum, magnesium, petroleum.";
  ASSERT_TRUE(SendTx(reinterpret_cast<const uint8_t*>(test_data_b.data()), test_data_b.size()));
  ASSERT_TRUE(SocketReadExpect(&socket, reinterpret_cast<const uint8_t*>(test_data_b.data()),
                               test_data_b.size()));
  UnconfigureDevice();
}

TEST_F(VsockUsbTest, DataFromHostQueuedDatagrams) {
  ConfigureDevice();
  auto callback = SetupCallback(1);
  zx::socket socket = WaitForSocket(*callback);
  ASSERT_TRUE(socket.is_valid());

  std::vector<std::vector<uint8_t>> test_packets;
  for (size_t i = 0; i < 50; ++i) {
    std::vector<uint8_t> pkt(256, static_cast<uint8_t>(i));
    ASSERT_TRUE(SendTx(pkt.data(), pkt.size()));
    test_packets.push_back(std::move(pkt));
  }

  driver_test().runtime().RunUntilIdle();

  for (size_t i = 0; i < test_packets.size(); ++i) {
    std::vector<uint8_t> buf(test_packets[i].size());
    size_t actual = 0;
    while (true) {
      zx_status_t status = socket.read(0, buf.data(), buf.size(), &actual);
      if (status == ZX_OK) {
        break;
      }
      ASSERT_EQ(status, ZX_ERR_SHOULD_WAIT);
      driver_test().runtime().RunUntilIdle();
    }
    ASSERT_EQ(actual, test_packets[i].size());
    ASSERT_EQ(buf, test_packets[i]);
  }

  UnconfigureDevice();
}

TEST_F(VsockUsbTest, Reset) {
  ConfigureDevice();
  auto callback = SetupCallback(1);
  zx::socket socket0 = WaitForSocket(*callback);
  ASSERT_TRUE(socket0.is_valid());

  std::string_view test_data =
      "A basket of biscuits, a basket of mixed biscuits and a biscuit mixer.";
  ASSERT_TRUE(SendTx(reinterpret_cast<const uint8_t*>(test_data.data()), test_data.size()));
  ASSERT_TRUE(SocketReadExpect(&socket0, reinterpret_cast<const uint8_t*>(test_data.data()),
                               test_data.size()));

  std::string_view test_data_b = "Aluminum, linoleum, magnesium, petroleum.";
  ASSERT_TRUE(SocketWriteAll(&socket0, reinterpret_cast<const uint8_t*>(test_data_b.data()),
                             test_data_b.size()));
  ASSERT_TRUE(
      GetRxConcatExpect(reinterpret_cast<const uint8_t*>(test_data_b.data()), test_data_b.size()));

  ResetDevice(callback);
  zx::socket socket1 = WaitForSocket(*callback);
  ASSERT_TRUE(socket1.is_valid());

  zx_signals_t pending;
  ASSERT_EQ(socket0.wait_one(ZX_SOCKET_PEER_CLOSED, zx::time::infinite(), &pending), ZX_OK);
  ASSERT_NE(pending & ZX_SOCKET_PEER_CLOSED, 0u);

  std::string_view test_data_c = "Around the rugged rocks the ragged rascals ran.";
  ASSERT_TRUE(SendTx(reinterpret_cast<const uint8_t*>(test_data_c.data()), test_data_c.size()));
  ASSERT_TRUE(SocketReadExpect(&socket1, reinterpret_cast<const uint8_t*>(test_data_c.data()),
                               test_data_c.size()));

  std::string_view test_data_d = "A proper copper coffee pot.";
  ASSERT_TRUE(SocketWriteAll(&socket1, reinterpret_cast<const uint8_t*>(test_data_d.data()),
                             test_data_d.size()));
  ASSERT_TRUE(
      GetRxConcatExpect(reinterpret_cast<const uint8_t*>(test_data_d.data()), test_data_d.size()));
  UnconfigureDevice();
}

TEST_F(VsockUsbTest, ResetMoreData) {
  ConfigureDevice();
  auto callback = SetupCallback(1);
  zx::socket socket0 = WaitForSocket(*callback);
  ASSERT_TRUE(socket0.is_valid());

  std::string_view test_data_a =
      "A basket of biscuits, a basket of mixed biscuits and a biscuit mixer.";
  std::string_view test_data_b = "Aluminum, linoleum, magnesium, petroleum.";
  std::string_view test_data_c = "Around the rugged rocks the ragged rascals ran.";
  std::string_view test_data_d = "A proper copper coffee pot.";

  for (int i = 0; i < 50; i++) {
    ASSERT_TRUE(SendTx(reinterpret_cast<const uint8_t*>(test_data_a.data()), test_data_a.size()));
    ASSERT_TRUE(SocketReadExpect(&socket0, reinterpret_cast<const uint8_t*>(test_data_a.data()),
                                 test_data_a.size()));

    ASSERT_TRUE(SocketWriteAll(&socket0, reinterpret_cast<const uint8_t*>(test_data_b.data()),
                               test_data_b.size()));
    ASSERT_TRUE(GetRxConcatExpect(reinterpret_cast<const uint8_t*>(test_data_b.data()),
                                  test_data_b.size()));

    ASSERT_TRUE(SendTx(reinterpret_cast<const uint8_t*>(test_data_c.data()), test_data_c.size()));
    ASSERT_TRUE(SocketReadExpect(&socket0, reinterpret_cast<const uint8_t*>(test_data_c.data()),
                                 test_data_c.size()));

    ASSERT_TRUE(SocketWriteAll(&socket0, reinterpret_cast<const uint8_t*>(test_data_d.data()),
                               test_data_d.size()));
    ASSERT_TRUE(GetRxConcatExpect(reinterpret_cast<const uint8_t*>(test_data_d.data()),
                                  test_data_d.size()));
  }
  ResetDevice(callback);
  zx::socket socket1 = WaitForSocket(*callback);
  ASSERT_TRUE(socket1.is_valid());

  zx_signals_t pending;
  ASSERT_EQ(socket0.wait_one(ZX_SOCKET_PEER_CLOSED, zx::time::infinite(), &pending), ZX_OK);
  ASSERT_NE(pending & ZX_SOCKET_PEER_CLOSED, 0u);

  for (int i = 0; i < 50; i++) {
    ASSERT_TRUE(SendTx(reinterpret_cast<const uint8_t*>(test_data_a.data()), test_data_a.size()));
    ASSERT_TRUE(SocketReadExpect(&socket1, reinterpret_cast<const uint8_t*>(test_data_a.data()),
                                 test_data_a.size()));

    ASSERT_TRUE(SocketWriteAll(&socket1, reinterpret_cast<const uint8_t*>(test_data_b.data()),
                               test_data_b.size()));
    ASSERT_TRUE(GetRxConcatExpect(reinterpret_cast<const uint8_t*>(test_data_b.data()),
                                  test_data_b.size()));

    ASSERT_TRUE(SendTx(reinterpret_cast<const uint8_t*>(test_data_c.data()), test_data_c.size()));
    ASSERT_TRUE(SocketReadExpect(&socket1, reinterpret_cast<const uint8_t*>(test_data_c.data()),
                                 test_data_c.size()));

    ASSERT_TRUE(SocketWriteAll(&socket1, reinterpret_cast<const uint8_t*>(test_data_d.data()),
                               test_data_d.size()));
    ASSERT_TRUE(GetRxConcatExpect(reinterpret_cast<const uint8_t*>(test_data_d.data()),
                                  test_data_d.size()));
  }
  UnconfigureDevice();
}

TEST_F(VsockUsbTest, Inspect) {
  ConfigureDevice();
  auto callback = SetupCallback(1);
  zx::socket socket = WaitForSocket(*callback);
  ASSERT_TRUE(socket.is_valid());

  std::string_view host_to_device_data = "Host to Device (RX for driver)";
  std::string_view device_to_host_data = "Device to Host (TX for driver)";

  ASSERT_TRUE(SendTx(reinterpret_cast<const uint8_t*>(host_to_device_data.data()),
                     host_to_device_data.size()));
  ASSERT_TRUE(SocketReadExpect(&socket,
                               reinterpret_cast<const uint8_t*>(host_to_device_data.data()),
                               host_to_device_data.size()));

  ASSERT_TRUE(SocketWriteAll(&socket, reinterpret_cast<const uint8_t*>(device_to_host_data.data()),
                             device_to_host_data.size()));
  ASSERT_TRUE(GetRxConcatExpect(reinterpret_cast<const uint8_t*>(device_to_host_data.data()),
                                device_to_host_data.size()));

  driver_test().runtime().RunUntil([&]() {
    bool has_pending = true;
    driver_test().RunInDriverContext(
        [&has_pending](VsockUsb& driver) { has_pending = driver.HasPendingTxRequests(); });
    return !has_pending;
  });

  driver_test().RunInDriverContext([tx_size = device_to_host_data.size(),
                                    rx_size = host_to_device_data.size()](VsockUsb& driver) {
    driver.GetThroughputTrackerForTesting().MeasureForTesting(zx::sec(1));

    auto hierarchy = usb_inspect::ReadHierarchyFromInspector(driver.inspector().inspector());

    auto* vsock_node = hierarchy.GetByPath({"vsock-usb"});
    ASSERT_TRUE(vsock_node != nullptr);

    const auto* state_prop = vsock_node->node().get_property<inspect::StringPropertyValue>("state");
    ASSERT_TRUE(state_prop != nullptr);
    EXPECT_EQ(state_prop->value(), "Running");

    const auto* online_prop = vsock_node->node().get_property<inspect::BoolPropertyValue>("online");
    ASSERT_TRUE(online_prop != nullptr);
    EXPECT_TRUE(online_prop->value());

    auto* bulk_in = hierarchy.GetByPath({"vsock-usb", "bulk_in"});

    ASSERT_TRUE(bulk_in != nullptr);
    auto err_in = usb_inspect::VerifyEndpointInspect(bulk_in, tx_size, std::nullopt, 0,
                                                     std::nullopt, tx_size);
    EXPECT_TRUE(err_in.is_ok()) << err_in.error_value();

    auto* bulk_out = hierarchy.GetByPath({"vsock-usb", "bulk_out"});
    ASSERT_TRUE(bulk_out != nullptr);
    auto err_out = usb_inspect::VerifyEndpointInspect(bulk_out, std::nullopt, rx_size, std::nullopt,
                                                      8, rx_size);
    EXPECT_TRUE(err_out.is_ok()) << err_out.error_value();
  });

  UnconfigureDevice();
}

TEST_F(VsockUsbTest, ShortFlagOnTxRequest) {
  ConfigureDevice();
  auto callback = SetupCallback(1);
  zx::socket socket = WaitForSocket(*callback);
  ASSERT_TRUE(socket.is_valid());
  EXPECT_EQ(callback->last_mtu(), VsockUsb::kFallbackMtu);

  // At default active MTU (1024 B), 500 B is short and 1024 B is full-MTU.
  std::vector<uint8_t> short_data(500, 0xAB);
  ASSERT_TRUE(SocketWriteAll(&socket, short_data.data(), short_data.size()));
  ASSERT_TRUE(GetRxConcatExpect(short_data.data(), short_data.size()));

  std::vector<uint8_t> default_mtu_data(VsockUsb::kDefaultMtu, 0xBC);
  ASSERT_TRUE(SocketWriteAll(&socket, default_mtu_data.data(), default_mtu_data.size()));
  ASSERT_TRUE(GetRxConcatExpect(default_mtu_data.data(), default_mtu_data.size()));

  // After raising active MTU to kFallbackMtu (4096 B), 1024 B is short and 4096 B is full-MTU.
  SetTransferMtu(VsockUsb::kFallbackMtu);
  ASSERT_TRUE(SocketWriteAll(&socket, default_mtu_data.data(), default_mtu_data.size()));
  ASSERT_TRUE(GetRxConcatExpect(default_mtu_data.data(), default_mtu_data.size()));

  std::vector<uint8_t> mtu_data(VsockUsb::kFallbackMtu, 0xCD);
  ASSERT_TRUE(SocketWriteAll(&socket, mtu_data.data(), mtu_data.size()));
  ASSERT_TRUE(GetRxConcatExpect(mtu_data.data(), mtu_data.size()));

  std::vector<uint8_t> another_short(1, 0xEF);
  ASSERT_TRUE(SocketWriteAll(&socket, another_short.data(), another_short.size()));
  ASSERT_TRUE(GetRxConcatExpect(another_short.data(), another_short.size()));

  UnconfigureDevice();
}

// Tests re-entrant handling when UnconfigureEndpoints() is called while the driver is already
// in the ShuttingDown state (e.g. from an incoming FIDL call during teardown).
TEST_F(VsockUsbTest, TeardownRace) {
  ConfigureDevice();
  ExpectDisableEndpoints();

  auto shutdown_done = std::make_shared<std::atomic<bool>>(false);
  auto completer = [shutdown_done]() { shutdown_done->store(true); };

  driver_test().RunInDriverContext([&](VsockUsb& driver) {
    VsockUsbTestHelper::Shutdown(driver, std::move(completer));

    zx_status_t status = VsockUsbTestHelper::UnconfigureEndpoints(driver);
    EXPECT_EQ(status, ZX_OK);
  });

  driver_test().runtime().RunUntil([&]() { return shutdown_done->load(); });
}

// Verifies that SetConfigured(false) and SetConfigured(true) both reply ZX_OK
// without configuring or disabling endpoints when the driver is shutting down.
TEST_F(VsockUsbTest, SetConfiguredWhileShuttingDown) {
  ConfigureDevice();
  ExpectDisableEndpoints();

  auto shutdown_done = std::make_shared<std::atomic<bool>>(false);
  driver_test().RunInDriverContext([&](VsockUsb& driver) {
    VsockUsbTestHelper::Shutdown(driver, [shutdown_done]() { shutdown_done->store(true); });
  });

  fidl::Result uncfg_res = function_client_->SetConfigured({{
      .configured = false,
      .speed = fdescriptor::UsbSpeed::kHigh,
  }});
  ASSERT_TRUE(uncfg_res.is_ok()) << uncfg_res.error_value().FormatDescription();

  fidl::Result cfg_res = function_client_->SetConfigured({{
      .configured = true,
      .speed = fdescriptor::UsbSpeed::kHigh,
  }});
  ASSERT_TRUE(cfg_res.is_ok()) << cfg_res.error_value().FormatDescription();

  driver_test().runtime().RunUntil([&]() { return shutdown_done->load(); });
}

// Tests that multiple concurrent or post-shutdown callbacks registered with Shutdown() are all
// invoked reliably without dropping completers.
TEST_F(VsockUsbTest, MultipleShutdownCallbacks) {
  ConfigureDevice();
  ExpectDisableEndpoints();

  auto shutdown_done_1 = std::make_shared<std::atomic<bool>>(false);
  auto shutdown_done_2 = std::make_shared<std::atomic<bool>>(false);
  auto shutdown_done_post = std::make_shared<std::atomic<bool>>(false);

  driver_test().RunInDriverContext([&](VsockUsb& driver) {
    VsockUsbTestHelper::Shutdown(driver, [shutdown_done_1]() { shutdown_done_1->store(true); });
    VsockUsbTestHelper::Shutdown(driver, [shutdown_done_2]() { shutdown_done_2->store(true); });
  });

  driver_test().runtime().RunUntil(
      [&]() { return shutdown_done_1->load() && shutdown_done_2->load(); });

  driver_test().RunInDriverContext([&](VsockUsb& driver) {
    VsockUsbTestHelper::Shutdown(driver,
                                 [shutdown_done_post]() { shutdown_done_post->store(true); });
  });

  EXPECT_TRUE(shutdown_done_post->load());
}

TEST_F(VsockUsbTest, CleanShutdownWithCanceledRequestsInFlight) {
  ConfigureDevice();
  // While running, RX requests are queued in flight on the out endpoint.
  driver_test().RunInDriverContext(
      [](VsockUsb& driver) { EXPECT_TRUE(driver.HasPendingRxRequests()); });

  // Connect socket and queue a TX write request so both RX and TX requests are in flight.
  auto callback = SetupCallback(1);
  zx::socket socket = WaitForSocket(*callback);
  ASSERT_TRUE(socket.is_valid());

  std::string_view test_data = "shutdown_tx_data";
  ASSERT_TRUE(SocketWriteAll(&socket, reinterpret_cast<const uint8_t*>(test_data.data()),
                             test_data.size()));
  driver_test().runtime().RunUntil([&]() {
    bool has_tx = false;
    driver_test().RunInDriverContext(
        [&](VsockUsb& driver) { has_tx = driver.HasPendingTxRequests(); });
    return has_tx;
  });

  // Stop the driver with both RX and TX requests in flight. StopDriver() invokes VsockUsb::Stop ->
  // Shutdown(), which cancels all in-flight requests, disables endpoints, and unpins all VMOs.
  ExpectDisableEndpoints();
  zx::result<> result = driver_test().StopDriver();
  EXPECT_TRUE(result.is_ok());
  driver_stopped_ = true;

  driver_test().RunInEnvironmentTypeContext([](VsockUsbEnvironment& env) {
    EXPECT_EQ(env.fake_usb_->fake_endpoint(kBulkOutEndpoint).registered_vmo_count(), 0u);
    EXPECT_EQ(env.fake_usb_->fake_endpoint(kBulkInEndpoint).registered_vmo_count(), 0u);
  });
}

TEST_F(VsockUsbTest, SetInterfaceCompliance) {
  // 1. SetInterface called while device is unconfigured returns ZX_ERR_BAD_STATE.
  fidl::Result unconfigured_res = function_client_->SetInterface({{
      .interface = kInterfaceNum,
      .alt_setting = 0,
  }});
  ASSERT_TRUE(unconfigured_res.is_error());
  ASSERT_TRUE(unconfigured_res.error_value().is_domain_error());
  EXPECT_EQ(unconfigured_res.error_value().domain_error(), ZX_ERR_BAD_STATE);

  ConfigureDevice();
  auto callback = SetupCallback(1);
  zx::socket socket = WaitForSocket(*callback);
  ASSERT_TRUE(socket.is_valid());

  // 2. Bidirectional data transfer over active socket before SetInterface.
  std::string_view test_target_data = "Data from target before SetInterface";
  ASSERT_TRUE(SocketWriteAll(&socket, reinterpret_cast<const uint8_t*>(test_target_data.data()),
                             test_target_data.size()));
  ASSERT_TRUE(GetRxConcatExpect(reinterpret_cast<const uint8_t*>(test_target_data.data()),
                                test_target_data.size()));

  std::string_view test_host_data = "Data from host before SetInterface";
  ASSERT_TRUE(
      SendTx(reinterpret_cast<const uint8_t*>(test_host_data.data()), test_host_data.size()));
  ASSERT_TRUE(SocketReadExpect(&socket, reinterpret_cast<const uint8_t*>(test_host_data.data()),
                               test_host_data.size()));

  // 3. Standard host enumeration SET_INTERFACE(kInterfaceNum, 0).
  // Must return ZX_OK and NOT reconfigure endpoints or destroy the active socket.
  fidl::Result result = function_client_->SetInterface({{
      .interface = kInterfaceNum,
      .alt_setting = 0,
  }});
  ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
  driver_test().runtime().RunUntilIdle();

  // Socket must remain active and not closed.
  zx_signals_t pending = 0;
  zx_status_t wait_status =
      socket.wait_one(ZX_SOCKET_PEER_CLOSED, zx::time::infinite_past(), &pending);
  EXPECT_EQ(wait_status, ZX_ERR_TIMED_OUT);

  // In-flight RX requests remain queued and pending.
  driver_test().RunInDriverContext([](VsockUsb& driver) {
    EXPECT_TRUE(driver.HasPendingRxRequests());
    EXPECT_FALSE(driver.HasPendingTxRequests());
  });

  // 4. Bidirectional data transfer continues seamlessly on the existing socket.
  std::string_view test_target_data_b = "Data from target after SetInterface";
  ASSERT_TRUE(SocketWriteAll(&socket, reinterpret_cast<const uint8_t*>(test_target_data_b.data()),
                             test_target_data_b.size()));
  ASSERT_TRUE(GetRxConcatExpect(reinterpret_cast<const uint8_t*>(test_target_data_b.data()),
                                test_target_data_b.size()));

  std::string_view test_host_data_b = "Data from host after SetInterface";
  ASSERT_TRUE(
      SendTx(reinterpret_cast<const uint8_t*>(test_host_data_b.data()), test_host_data_b.size()));
  ASSERT_TRUE(SocketReadExpect(&socket, reinterpret_cast<const uint8_t*>(test_host_data_b.data()),
                               test_host_data_b.size()));

  UnconfigureDevice();
}

TEST_F(VsockUsbTest, UnconfigureEndpointsCancelsInFlightRequests) {
  ConfigureDevice();
  auto callback = SetupCallback(1);
  zx::socket socket = WaitForSocket(*callback);
  ASSERT_TRUE(socket.is_valid());

  // Queue a TX request into bulk IN so HasPendingTxRequests() becomes true.
  std::string_view tx_data = "Pending TX in-flight payload";
  ASSERT_TRUE(
      SocketWriteAll(&socket, reinterpret_cast<const uint8_t*>(tx_data.data()), tx_data.size()));
  driver_test().runtime().RunUntil([&]() {
    bool has_tx = false;
    driver_test().RunInDriverContext(
        [&](VsockUsb& driver) { has_tx = driver.HasPendingTxRequests(); });
    return has_tx;
  });

  // Both RX and TX requests are now in flight.
  driver_test().RunInDriverContext([](VsockUsb& driver) {
    EXPECT_TRUE(driver.HasPendingRxRequests());
    EXPECT_TRUE(driver.HasPendingTxRequests());
  });

  // UnconfigureDevice invokes UnconfigureEndpoints(), which calls CancelAllEndpoints()
  // on both endpoints and flushes/reclaims all in-flight RX and TX requests back to the pool.
  UnconfigureDevice();
  driver_test().runtime().RunUntil([&]() {
    bool has_pending = true;
    driver_test().RunInDriverContext([&](VsockUsb& driver) {
      has_pending = driver.HasPendingRxRequests() || driver.HasPendingTxRequests();
    });
    return !has_pending;
  });

  // Verify all requests are back in the pool and no requests remain in flight.
  driver_test().RunInDriverContext([](VsockUsb& driver) {
    EXPECT_FALSE(driver.HasPendingRxRequests());
    EXPECT_FALSE(driver.HasPendingTxRequests());
  });

  // Reconfigure immediately to confirm all requests can be re-queued without starvation.
  ConfigureDevice();
  driver_test().RunInDriverContext([](VsockUsb& driver) {
    EXPECT_TRUE(driver.HasPendingRxRequests());
    EXPECT_FALSE(driver.HasPendingTxRequests());
  });

  UnconfigureDevice();
}

TEST_F(VsockUsbTest, ReconfigurationDeliversSocketWithoutResettingCallback) {
  ConfigureDevice();
  // Expect two socket deliveries on the same callback across reconfiguration.
  auto callback = SetupCallback(2);
  zx::socket socket0 = WaitForSocket(*callback);
  ASSERT_TRUE(socket0.is_valid());

  // Simulate USB disconnect / bus reset (e.g. adbd restarting on adb root/unroot).
  UnconfigureDevice();
  driver_test().runtime().RunUntilIdle();

  // Re-configure without re-registering SetCallback.
  ConfigureDevice();
  zx::socket socket1 = WaitForSocket(*callback);
  ASSERT_TRUE(socket1.is_valid());

  // Verify that the old socket was torn down and peer was closed.
  zx_signals_t pending;
  ASSERT_EQ(socket0.wait_one(ZX_SOCKET_PEER_CLOSED, zx::time::infinite(), &pending), ZX_OK);
  ASSERT_NE(pending & ZX_SOCKET_PEER_CLOSED, 0u);

  // Verify that data can be transmitted across the reconfigured socket.
  std::string_view test_data = "reconfigured_socket_data";
  ASSERT_TRUE(SendTx(reinterpret_cast<const uint8_t*>(test_data.data()), test_data.size()));
  ASSERT_TRUE(SocketReadExpect(&socket1, reinterpret_cast<const uint8_t*>(test_data.data()),
                               test_data.size()));

  UnconfigureDevice();
}

TEST_F(VsockUsbTest, ClientSocketReconnectWhileConfigured) {
  ConfigureDevice();
  auto callback0 = SetupCallback(1);
  zx::socket socket0 = WaitForSocket(*callback0);
  ASSERT_TRUE(socket0.is_valid());

  // Simulate client component (e.g. /core/vsock) stopping and closing its socket while
  // USB endpoints remain configured.
  socket0.reset();
  driver_test().runtime().RunUntil([&]() {
    bool online = true;
    driver_test().RunInDriverContext(
        [&](VsockUsb& driver) { online = VsockUsbTestHelper::Online(driver); });
    return !online;
  });

  // Incoming packets while no client is connected are safely dropped and returned to pool.
  std::string_view dropped_data = "dropped_while_client_stopped";
  ASSERT_TRUE(SendTx(reinterpret_cast<const uint8_t*>(dropped_data.data()), dropped_data.size()));
  driver_test().runtime().RunUntil([&]() {
    size_t rx_in_flight = 8;
    driver_test().RunInDriverContext(
        [&](VsockUsb& driver) { rx_in_flight = VsockUsbTestHelper::RxInFlightCount(driver); });
    return rx_in_flight < 8;
  });

  // Simulate client component restarting and registering a new SetCallback while USB remains
  // configured. VsockUsb must start a fresh socket session, re-queue RX requests, and deliver
  // NewLink immediately.
  auto callback1 = SetupCallback(1);
  zx::socket socket1 = WaitForSocket(*callback1);
  ASSERT_TRUE(socket1.is_valid());

  std::string_view test_data = "reconnected_client_socket_data";
  ASSERT_TRUE(SendTx(reinterpret_cast<const uint8_t*>(test_data.data()), test_data.size()));
  ASSERT_TRUE(SocketReadExpect(&socket1, reinterpret_cast<const uint8_t*>(test_data.data()),
                               test_data.size()));

  UnconfigureDevice();
}

TEST_F(VsockUsbTest, SetInterfaceRestartsSessionAfterSocketCloseWhileEndpointsConfigured) {
  ConfigureDevice();
  auto callback = SetupCallback(2);
  zx::socket socket0 = WaitForSocket(*callback);
  ASSERT_TRUE(socket0.is_valid());

  // Close client socket so VsockUsb transitions to Unconfigured while endpoints_configured_
  // remains true.
  socket0.reset();
  driver_test().runtime().RunUntil([&]() {
    bool online = true;
    driver_test().RunInDriverContext(
        [&](VsockUsb& driver) { online = VsockUsbTestHelper::Online(driver); });
    return !online;
  });

  // Host sends SetInterface(kInterfaceNum, 0), invoking ConfigureEndpoints() while
  // endpoints_configured_ is already true. It must start a new socket session.
  fidl::Result res = function_client_->SetInterface({{
      .interface = kInterfaceNum,
      .alt_setting = 0,
  }});
  ASSERT_TRUE(res.is_ok()) << res.error_value().FormatDescription();

  zx::socket socket1 = WaitForSocket(*callback);
  ASSERT_TRUE(socket1.is_valid());

  UnconfigureDevice();
}

TEST_F(VsockUsbTest, ReadErrorDisconnectLoopRegression) {
  ConfigureDevice();
  auto callback = SetupCallback(1);
  zx::socket socket = WaitForSocket(*callback);
  ASSERT_TRUE(socket.is_valid());

  auto request = WaitForRequestOn(kBulkOutEndpoint);
  ASSERT_TRUE(request.has_value());

  size_t remaining_before = 0;
  driver_test().RunInEnvironmentTypeContext([&](VsockUsbEnvironment& env) {
    remaining_before = env.fake_usb_->fake_endpoint(kBulkOutEndpoint).pending_request_count();
  });
  size_t in_flight_before = 0;
  driver_test().RunInDriverContext(
      [&](VsockUsb& driver) { in_flight_before = VsockUsbTestHelper::RxInFlightCount(driver); });

  ASSERT_TRUE(CompleteMockUsbOutRequest(std::move(*request), kBulkOutEndpoint, nullptr, 0,
                                        ZX_ERR_IO_NOT_PRESENT));

  driver_test().runtime().RunUntil([&]() {
    bool offline = false;
    driver_test().RunInDriverContext(
        [&](VsockUsb& driver) { offline = !VsockUsbTestHelper::Online(driver); });
    return offline;
  });

  driver_test().RunInEnvironmentTypeContext([&](VsockUsbEnvironment& env) {
    EXPECT_EQ(env.fake_usb_->fake_endpoint(kBulkOutEndpoint).pending_request_count(),
              remaining_before);
  });
  driver_test().RunInDriverContext([&](VsockUsb& driver) {
    EXPECT_FALSE(VsockUsbTestHelper::Online(driver));
    EXPECT_EQ(VsockUsbTestHelper::RxInFlightCount(driver), in_flight_before - 1);
    EXPECT_EQ(VsockUsbTestHelper::FailedRxBytes(driver), 0u);
  });

  UnconfigureDevice();
}

TEST_F(VsockUsbTest, VmosRegisteredOnlyWhileConfigured) {
  driver_test().RunInEnvironmentTypeContext([](VsockUsbEnvironment& env) {
    EXPECT_EQ(env.fake_usb_->fake_endpoint(kBulkOutEndpoint).registered_vmo_count(), 0u);
    EXPECT_EQ(env.fake_usb_->fake_endpoint(kBulkInEndpoint).registered_vmo_count(), 0u);
  });

  ConfigureDevice();
  driver_test().RunInEnvironmentTypeContext([](VsockUsbEnvironment& env) {
    EXPECT_EQ(env.fake_usb_->fake_endpoint(kBulkOutEndpoint).registered_vmo_count(), 8u);
    EXPECT_EQ(env.fake_usb_->fake_endpoint(kBulkInEndpoint).registered_vmo_count(), 8u);
  });

  UnconfigureDevice();
  driver_test().RunInEnvironmentTypeContext([](VsockUsbEnvironment& env) {
    EXPECT_EQ(env.fake_usb_->fake_endpoint(kBulkOutEndpoint).registered_vmo_count(), 0u);
    EXPECT_EQ(env.fake_usb_->fake_endpoint(kBulkInEndpoint).registered_vmo_count(), 0u);
  });

  // Re-configuring registers fresh VMOs and transfers data normally.
  ConfigureDevice();
  auto callback = SetupCallback(1);
  zx::socket socket = WaitForSocket(*callback);
  ASSERT_TRUE(socket.is_valid());
  std::string_view payload = "After re-registering VMOs";
  ASSERT_TRUE(SendTx(reinterpret_cast<const uint8_t*>(payload.data()), payload.size()));
  ASSERT_TRUE(
      SocketReadExpect(&socket, reinterpret_cast<const uint8_t*>(payload.data()), payload.size()));
  UnconfigureDevice();
}

TEST_F(VsockUsbTest, ConfigureRollbackOnRegisterVmosFailure) {
  driver_test().RunInEnvironmentTypeContext([](VsockUsbEnvironment& env) {
    env.fake_usb_->ExpectConfigureEndpoint(kBulkInEndpoint);
    env.fake_usb_->ExpectConfigureEndpoint(kBulkOutEndpoint);
    env.fake_usb_->fake_endpoint(kBulkOutEndpoint).set_register_vmo_limit(0);
    env.fake_usb_->ExpectDisableEndpoint(kBulkOutEndpoint);
    env.fake_usb_->ExpectDisableEndpoint(kBulkInEndpoint);
  });

  fidl::Result res = function_client_->SetConfigured({{
      .configured = true,
      .speed = fdescriptor::UsbSpeed::kHigh,
  }});
  ASSERT_TRUE(res.is_error());
  ASSERT_TRUE(res.error_value().is_domain_error());
  EXPECT_EQ(res.error_value().domain_error(), ZX_ERR_NO_RESOURCES);

  driver_test().RunInEnvironmentTypeContext([](VsockUsbEnvironment& env) {
    EXPECT_EQ(env.fake_usb_->fake_endpoint(kBulkOutEndpoint).registered_vmo_count(), 0u);
    EXPECT_EQ(env.fake_usb_->fake_endpoint(kBulkInEndpoint).registered_vmo_count(), 0u);
    env.fake_usb_->fake_endpoint(kBulkOutEndpoint).set_register_vmo_limit(std::nullopt);
  });

  // Subsequent configure succeeds cleanly.
  ConfigureDevice();
  UnconfigureDevice();
}

TEST_F(VsockUsbTest, ConfigureContinuesWithPartialRequestPool) {
  driver_test().RunInEnvironmentTypeContext([](VsockUsbEnvironment& env) {
    env.fake_usb_->fake_endpoint(kBulkOutEndpoint).set_register_vmo_limit(2);
    env.fake_usb_->fake_endpoint(kBulkInEndpoint).set_register_vmo_limit(3);
  });

  ConfigureDevice();
  driver_test().RunInEnvironmentTypeContext([](VsockUsbEnvironment& env) {
    EXPECT_EQ(env.fake_usb_->fake_endpoint(kBulkOutEndpoint).registered_vmo_count(), 2u);
    EXPECT_EQ(env.fake_usb_->fake_endpoint(kBulkInEndpoint).registered_vmo_count(), 3u);
  });

  auto callback = SetupCallback(1);
  zx::socket socket = WaitForSocket(*callback);
  ASSERT_TRUE(socket.is_valid());

  std::string_view host_data = "partial_pool_rx";
  ASSERT_TRUE(SendTx(reinterpret_cast<const uint8_t*>(host_data.data()), host_data.size()));
  ASSERT_TRUE(SocketReadExpect(&socket, reinterpret_cast<const uint8_t*>(host_data.data()),
                               host_data.size()));

  std::string_view device_data = "partial_pool_tx";
  ASSERT_TRUE(SocketWriteAll(&socket, reinterpret_cast<const uint8_t*>(device_data.data()),
                             device_data.size()));
  ASSERT_TRUE(
      GetRxConcatExpect(reinterpret_cast<const uint8_t*>(device_data.data()), device_data.size()));

  UnconfigureDevice();
  driver_test().RunInEnvironmentTypeContext([](VsockUsbEnvironment& env) {
    EXPECT_EQ(env.fake_usb_->fake_endpoint(kBulkOutEndpoint).registered_vmo_count(), 0u);
    EXPECT_EQ(env.fake_usb_->fake_endpoint(kBulkInEndpoint).registered_vmo_count(), 0u);
    env.fake_usb_->fake_endpoint(kBulkOutEndpoint).set_register_vmo_limit(std::nullopt);
    env.fake_usb_->fake_endpoint(kBulkInEndpoint).set_register_vmo_limit(std::nullopt);
  });
}

TEST_F(VsockUsbTest, UnconfigureBeforeCallbackDoesNotDeliverClosedSocket) {
  // Configure without a callback (creates peer_socket_), then unconfigure before SetCallback().
  ConfigureDevice();
  UnconfigureDevice();
  driver_test().runtime().RunUntilIdle();

  // Registering a callback while unconfigured must not deliver the closed peer_socket_ from the
  // prior session.
  auto callback = SetupCallback(1);
  driver_test().runtime().RunUntilIdle();

  // Configuring a fresh session delivers a single open socket.
  ConfigureDevice();
  zx::socket socket = WaitForSocket(*callback);
  ASSERT_TRUE(socket.is_valid());

  std::string_view payload = "fresh_socket_after_unconfigure";
  ASSERT_TRUE(SendTx(reinterpret_cast<const uint8_t*>(payload.data()), payload.size()));
  ASSERT_TRUE(
      SocketReadExpect(&socket, reinterpret_cast<const uint8_t*>(payload.data()), payload.size()));

  UnconfigureDevice();
}

TEST_F(VsockUsbTest, IoNotPresentBeforeCallbackDoesNotDeliverClosedSocket) {
  // Configure without a callback (creates Running with a buffered peer socket), then deliver
  // ZX_ERR_IO_NOT_PRESENT on Bulk OUT before SetCallback() is called.
  ConfigureDevice();

  auto request = WaitForRequestOn(kBulkOutEndpoint);
  ASSERT_TRUE(request.has_value());
  ASSERT_TRUE(CompleteMockUsbOutRequest(std::move(*request), kBulkOutEndpoint, nullptr, 0,
                                        ZX_ERR_IO_NOT_PRESENT));
  driver_test().runtime().RunUntil([&]() {
    bool offline = false;
    driver_test().RunInDriverContext(
        [&](VsockUsb& driver) { offline = !VsockUsbTestHelper::Online(driver); });
    return offline;
  });

  // Registering a callback must start a fresh open session rather than delivering the closed peer
  // socket from the disconnected session.
  auto callback = SetupCallback(1);
  zx::socket socket = WaitForSocket(*callback);
  ASSERT_TRUE(socket.is_valid());

  zx_signals_t pending = 0;
  EXPECT_EQ(socket.wait_one(ZX_SOCKET_PEER_CLOSED, zx::time::infinite_past(), &pending),
            ZX_ERR_TIMED_OUT);

  std::string_view payload = "fresh_socket_after_io_not_present";
  ASSERT_TRUE(SendTx(reinterpret_cast<const uint8_t*>(payload.data()), payload.size()));
  ASSERT_TRUE(
      SocketReadExpect(&socket, reinterpret_cast<const uint8_t*>(payload.data()), payload.size()));

  UnconfigureDevice();
}

TEST_F(VsockUsbTest, IoNotPresentCompletingUnconfigurePreservesDeferredConfigure) {
  ConfigureDevice();
  auto callback = SetupCallback(2);
  zx::socket socket1 = WaitForSocket(*callback);
  ASSERT_TRUE(socket1.is_valid());

  // Pop one Bulk OUT request so SetConfigured(false) cannot finish draining until it completes.
  auto held_req = WaitForRequestOn(kBulkOutEndpoint);
  ASSERT_TRUE(held_req.has_value());

  async::Loop client_loop(&kAsyncLoopConfigNeverAttachToThread);
  client_loop.StartThread("vsock-usb-test-fn-client");
  fidl::SharedClient<fuchsia_hardware_usb_function::UsbFunctionInterface> async_fn_client(
      function_client_.TakeClientEnd(), client_loop.dispatcher());

  ExpectDisableEndpoints();
  ExpectConfigureEndpoints();

  std::atomic<bool> unconfig_done = false;
  std::atomic<bool> reconfig_done = false;
  std::atomic<zx_status_t> unconfig_status = ZX_ERR_INTERNAL;
  std::atomic<zx_status_t> reconfig_status = ZX_ERR_INTERNAL;
  std::atomic<bool> final_unconfig_done = false;
  auto shutdown_loop = fit::defer([&] { client_loop.Shutdown(); });

  async_fn_client->SetConfigured({{.configured = false}})
      .Then([&](fidl::Result<fuchsia_hardware_usb_function::UsbFunctionInterface::SetConfigured>&
                    result) {
        unconfig_status.store(result.is_ok() ? ZX_OK : ZX_ERR_IO);
        unconfig_done.store(true);
      });
  async_fn_client->SetConfigured({{.configured = true, .speed = fdescriptor::UsbSpeed::kHigh}})
      .Then([&](fidl::Result<fuchsia_hardware_usb_function::UsbFunctionInterface::SetConfigured>&
                    result) {
        reconfig_status.store(result.is_ok() ? ZX_OK : ZX_ERR_IO);
        reconfig_done.store(true);
      });

  // Wait until SetConfigured(false) has started draining and cancelled the other requests.
  driver_test().runtime().RunUntil([&]() {
    bool waiting = false;
    driver_test().RunInDriverContext([&](VsockUsb& driver) {
      waiting =
          !VsockUsbTestHelper::Online(driver) && VsockUsbTestHelper::RxInFlightCount(driver) == 1u;
    });
    return waiting;
  });
  EXPECT_FALSE(unconfig_done.load());
  EXPECT_FALSE(reconfig_done.load());

  // Complete the final held Bulk OUT request with ZX_ERR_IO_NOT_PRESENT, which finishes the
  // unconfigure drain and runs the deferred ConfigureEndpoints() inside CheckUnconfigureComplete().
  ASSERT_TRUE(CompleteMockUsbOutRequest(std::move(*held_req), kBulkOutEndpoint, nullptr, 0,
                                        ZX_ERR_IO_NOT_PRESENT));

  driver_test().runtime().RunUntil([&]() { return unconfig_done.load() && reconfig_done.load(); });
  EXPECT_EQ(unconfig_status.load(), ZX_OK);
  EXPECT_EQ(reconfig_status.load(), ZX_OK);

  // The deferred ConfigureEndpoints() session must remain Running with a live peer socket.
  driver_test().RunInDriverContext(
      [](VsockUsb& driver) { EXPECT_TRUE(VsockUsbTestHelper::Online(driver)); });
  zx::socket socket2 = WaitForSocket(*callback);
  ASSERT_TRUE(socket2.is_valid());
  zx_signals_t pending = 0;
  EXPECT_EQ(socket2.wait_one(ZX_SOCKET_PEER_CLOSED, zx::time::infinite_past(), &pending),
            ZX_ERR_TIMED_OUT);

  std::string_view payload = "deferred_configure_preserved";
  ASSERT_TRUE(SendTx(reinterpret_cast<const uint8_t*>(payload.data()), payload.size()));
  ASSERT_TRUE(
      SocketReadExpect(&socket2, reinterpret_cast<const uint8_t*>(payload.data()), payload.size()));

  // Unconfigure via the async client and shut down its loop cleanly before TearDown().
  ExpectDisableEndpoints();
  async_fn_client->SetConfigured({{.configured = false}})
      .Then([&](fidl::Result<fuchsia_hardware_usb_function::UsbFunctionInterface::SetConfigured>&
                    result) {
        EXPECT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
        final_unconfig_done.store(true);
      });
  driver_test().runtime().RunUntil([&]() { return final_unconfig_done.load(); });
  shutdown_loop.call();
}

TEST_F(VsockUsbDeferredStartTest, NonScatterGatherFallsBackTo4KiB) {
  StartDriverWithSetup([](VsockUsbEnvironment& env) {
    env.out_supports_sg_ = false;
    env.in_supports_sg_ = false;
  });

  driver_test().RunInDriverContext(
      [](VsockUsb& driver) { EXPECT_EQ(driver.Mtu(), VsockUsb::kFallbackMtu); });
  driver_test().RunInEnvironmentTypeContext([](VsockUsbEnvironment& env) {
    for (uint8_t ep : {kBulkOutEndpoint, kBulkInEndpoint}) {
      EXPECT_TRUE(env.fake_usb_->fake_endpoint(ep).registered_vmo_sizes().empty());
    }
  });

  ConfigureDevice();
  driver_test().RunInEnvironmentTypeContext([](VsockUsbEnvironment& env) {
    for (uint8_t ep : {kBulkOutEndpoint, kBulkInEndpoint}) {
      auto sizes = env.fake_usb_->fake_endpoint(ep).registered_vmo_sizes();
      ASSERT_EQ(sizes.size(), 8u);
      for (uint64_t size : sizes) {
        EXPECT_EQ(size, VsockUsb::kFallbackMtu);
      }
    }
  });
  auto callback = SetupCallback(1);
  zx::socket socket = WaitForSocket(*callback);
  ASSERT_TRUE(socket.is_valid());
  EXPECT_EQ(callback->last_mtu(), VsockUsb::kFallbackMtu);
  UnconfigureDevice();
}

TEST_F(VsockUsbDeferredStartTest, GetInfoErrorFallsBackTo4KiB) {
  StartDriverWithSetup([](VsockUsbEnvironment& env) {
    env.out_get_info_error_ = ZX_ERR_NOT_SUPPORTED;
    env.in_supports_sg_ = true;
  });

  driver_test().RunInDriverContext(
      [](VsockUsb& driver) { EXPECT_EQ(driver.Mtu(), VsockUsb::kFallbackMtu); });
}

TEST_F(VsockUsbDeferredStartTest, AsymmetricScatterGatherFallsBackTo4KiB) {
  StartDriverWithSetup([](VsockUsbEnvironment& env) {
    env.out_supports_sg_ = true;
    env.in_supports_sg_ = false;
  });

  driver_test().RunInDriverContext(
      [](VsockUsb& driver) { EXPECT_EQ(driver.Mtu(), VsockUsb::kFallbackMtu); });
}

TEST_F(VsockUsbDeferredStartTest, ScatterGatherMultiPageTransfers) {
  StartDriverWithSetup([](VsockUsbEnvironment& env) {
    env.out_supports_sg_ = true;
    env.in_supports_sg_ = true;
  });

  driver_test().RunInDriverContext(
      [](VsockUsb& driver) { EXPECT_EQ(driver.Mtu(), VsockUsb::kScatterGatherMtu); });
  driver_test().RunInEnvironmentTypeContext([](VsockUsbEnvironment& env) {
    for (uint8_t ep : {kBulkOutEndpoint, kBulkInEndpoint}) {
      EXPECT_TRUE(env.fake_usb_->fake_endpoint(ep).registered_vmo_sizes().empty());
    }
  });

  ConfigureDevice();
  driver_test().RunInEnvironmentTypeContext([](VsockUsbEnvironment& env) {
    for (uint8_t ep : {kBulkOutEndpoint, kBulkInEndpoint}) {
      auto sizes = env.fake_usb_->fake_endpoint(ep).registered_vmo_sizes();
      ASSERT_EQ(sizes.size(), 8u);
      for (uint64_t size : sizes) {
        EXPECT_EQ(size, VsockUsb::kScatterGatherMtu);
      }
    }
  });
  auto callback = SetupCallback(1);
  zx::socket socket = WaitForSocket(*callback);
  ASSERT_TRUE(socket.is_valid());
  EXPECT_EQ(callback->last_mtu(), VsockUsb::kScatterGatherMtu);

  // Bulk OUT starts queued at kDefaultMtu (1024 B) for V0-V2 compatibility until SetTransferMtu.
  driver_test().runtime().RunUntil([&] {
    size_t pending = 0;
    driver_test().RunInEnvironmentTypeContext([&](VsockUsbEnvironment& env) {
      pending = env.fake_usb_->fake_endpoint(kBulkOutEndpoint).pending_request_count();
    });
    return pending == 8u;
  });
  driver_test().RunInEnvironmentTypeContext([](VsockUsbEnvironment& env) {
    auto sizes = env.fake_usb_->fake_endpoint(kBulkOutEndpoint).pending_request_sizes();
    ASSERT_EQ(sizes.size(), 8u);
    for (size_t size : sizes) {
      EXPECT_EQ(size, VsockUsb::kDefaultMtu);
    }
  });

  SetTransferMtu(VsockUsb::kScatterGatherMtu);
  driver_test().runtime().RunUntil([&] {
    size_t pending = 0;
    driver_test().RunInEnvironmentTypeContext([&](VsockUsbEnvironment& env) {
      pending = env.fake_usb_->fake_endpoint(kBulkOutEndpoint).pending_request_count();
    });
    return pending == 8u;
  });
  driver_test().RunInEnvironmentTypeContext([](VsockUsbEnvironment& env) {
    auto sizes = env.fake_usb_->fake_endpoint(kBulkOutEndpoint).pending_request_sizes();
    ASSERT_EQ(sizes.size(), 8u);
    for (size_t size : sizes) {
      EXPECT_EQ(size, VsockUsb::kScatterGatherMtu);
    }
  });

  // Multi-page host -> target (RX) datagram at full scatter-gather MTU.
  std::vector<uint8_t> rx_full(VsockUsb::kScatterGatherMtu);
  for (size_t i = 0; i < rx_full.size(); ++i) {
    rx_full[i] = static_cast<uint8_t>((i * 31u) & 0xFFu);
  }
  ASSERT_TRUE(SendTx(rx_full.data(), rx_full.size()));
  ASSERT_TRUE(SocketReadExpect(&socket, rx_full.data(), rx_full.size()));

  // Multi-page target -> host (TX) datagram at full MTU (`short_ == false`) and short packet
  // (`short_ == true`).
  std::vector<uint8_t> tx_full(VsockUsb::kScatterGatherMtu);
  for (size_t i = 0; i < tx_full.size(); ++i) {
    tx_full[i] = static_cast<uint8_t>(((i * 17u) + 5u) & 0xFFu);
  }
  ASSERT_TRUE(SocketWriteAll(&socket, tx_full.data(), tx_full.size()));
  ASSERT_TRUE(GetRxConcatExpect(tx_full.data(), tx_full.size()));

  std::vector<uint8_t> tx_short(5120, 0x5A);
  ASSERT_TRUE(SocketWriteAll(&socket, tx_short.data(), tx_short.size()));
  ASSERT_TRUE(GetRxConcatExpect(tx_short.data(), tx_short.size()));

  UnconfigureDevice();
}

TEST_F(VsockUsbDeferredStartTest, ScatterGatherFullSocketBackpressureWaitsOnThreshold) {
  StartDriverWithSetup([](VsockUsbEnvironment& env) {
    env.out_supports_sg_ = true;
    env.in_supports_sg_ = true;
  });

  ConfigureDevice();
  auto callback = SetupCallback(1);
  zx::socket socket = WaitForSocket(*callback);
  ASSERT_TRUE(socket.is_valid());

  driver_test().RunInDriverContext([](VsockUsb& driver) {
    EXPECT_EQ(VsockUsbTestHelper::SocketTxThreshold(driver), VsockUsb::kDefaultMtu);
  });

  SetTransferMtu(VsockUsb::kScatterGatherMtu);

  driver_test().RunInDriverContext([](VsockUsb& driver) {
    EXPECT_EQ(VsockUsbTestHelper::SocketTxThreshold(driver), VsockUsb::kScatterGatherMtu);
  });

  // Push 9 x 32 KiB RX datagrams without reading from the peer socket. Eight datagrams fill
  // 262,144 of the 264,160-byte Zircon datagram socket (leaving 2,016 bytes free, so
  // ZX_SOCKET_WRITABLE remains asserted while ZX_SOCKET_WRITE_THRESHOLD clears). The 9th datagram
  // must park on write_waiter_ without busy-spinning and drain once the peer reads.
  constexpr size_t kDatagramCount = 9;
  std::vector<std::vector<uint8_t>> payloads;
  payloads.reserve(kDatagramCount);
  for (size_t i = 0; i < kDatagramCount; ++i) {
    std::vector<uint8_t> payload(VsockUsb::kScatterGatherMtu, static_cast<uint8_t>(0x10 + i));
    ASSERT_TRUE(SendTx(payload.data(), payload.size()));
    payloads.push_back(std::move(payload));
  }

  driver_test().runtime().RunUntil([&] {
    bool parked = false;
    driver_test().RunInDriverContext(
        [&](VsockUsb& driver) { parked = VsockUsbTestHelper::WritesWaitingAndParked(driver); });
    return parked;
  });

  driver_test().RunInDriverContext([](VsockUsb& driver) {
    const zx_signals_t signals = VsockUsbTestHelper::SocketSignals(driver);
    EXPECT_NE(signals & ZX_SOCKET_WRITABLE, 0u);
    EXPECT_EQ(signals & ZX_SOCKET_WRITE_THRESHOLD, 0u);
  });

  for (const auto& payload : payloads) {
    ASSERT_TRUE(SocketReadExpect(&socket, payload.data(), payload.size()));
  }

  UnconfigureDevice();
}

TEST_F(VsockUsbDeferredStartTest, SetTransferMtuResizesAndValidates) {
  StartDriverWithSetup([](VsockUsbEnvironment& env) {
    env.out_supports_sg_ = true;
    env.in_supports_sg_ = true;
  });

  // Unconfigured link rejects SetTransferMtu with ZX_ERR_BAD_STATE.
  {
    auto res = client_->SetTransferMtu(0, VsockUsb::kFallbackMtu);
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), ZX_ERR_BAD_STATE);
  }

  ConfigureDevice();
  auto callback = SetupCallback(1);
  zx::socket socket = WaitForSocket(*callback);
  ASSERT_TRUE(socket.is_valid());
  const uint64_t link_id_1 = callback->last_link_id();
  EXPECT_GT(link_id_1, 0u);

  // Out-of-range values fail with ZX_ERR_INVALID_ARGS.
  for (uint32_t bad_mtu :
       {uint32_t{VsockUsb::kDefaultMtu - 1}, uint32_t{VsockUsb::kScatterGatherMtu + 1}}) {
    auto res = client_->SetTransferMtu(link_id_1, bad_mtu);
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), ZX_ERR_INVALID_ARGS);
  }

  // Mismatched link_id fails with ZX_ERR_BAD_STATE without resizing.
  {
    auto res = client_->SetTransferMtu(link_id_1 + 1, VsockUsb::kScatterGatherMtu);
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), ZX_ERR_BAD_STATE);
  }

  auto wait_bulk_out_sizes = [&](size_t expected_size) {
    driver_test().runtime().RunUntil([&] {
      bool match = false;
      driver_test().RunInEnvironmentTypeContext([&](VsockUsbEnvironment& env) {
        auto sizes = env.fake_usb_->fake_endpoint(kBulkOutEndpoint).pending_request_sizes();
        match = sizes.size() == 8u && std::ranges::all_of(sizes, [expected_size](size_t s) {
                  return s == expected_size;
                });
      });
      return match;
    });
  };

  wait_bulk_out_sizes(VsockUsb::kDefaultMtu);

  // Same-size SetTransferMtu is a no-op success.
  SetTransferMtu(link_id_1, VsockUsb::kDefaultMtu);
  wait_bulk_out_sizes(VsockUsb::kDefaultMtu);

  // Resize up to 32 KiB, then to an unaligned 1500 B MTU (Bulk OUT rounds up to 1536 B MPS
  // multiple), then back down to 1024 B.
  SetTransferMtu(link_id_1, VsockUsb::kScatterGatherMtu);
  wait_bulk_out_sizes(VsockUsb::kScatterGatherMtu);

  SetTransferMtu(link_id_1, 1500);
  driver_test().RunInDriverContext([](VsockUsb& driver) { EXPECT_EQ(driver.ActiveMtu(), 1500u); });
  wait_bulk_out_sizes(1536);

  SetTransferMtu(link_id_1, VsockUsb::kDefaultMtu);
  driver_test().RunInDriverContext(
      [](VsockUsb& driver) { EXPECT_EQ(driver.ActiveMtu(), VsockUsb::kDefaultMtu); });
  wait_bulk_out_sizes(VsockUsb::kDefaultMtu);

  // Resize back up to 32 KiB, then simulate a client socket disconnect and SetCallback reconnect
  // while USB remains configured: NewLink must be deferred until Bulk OUT reset completes at
  // kDefaultMtu (1024 B), and stale link_id_1 must be rejected on the new link.
  SetTransferMtu(link_id_1, VsockUsb::kScatterGatherMtu);
  wait_bulk_out_sizes(VsockUsb::kScatterGatherMtu);

  socket.reset();
  driver_test().runtime().RunUntil([&] {
    bool online = true;
    driver_test().RunInDriverContext(
        [&](VsockUsb& driver) { online = VsockUsbTestHelper::Online(driver); });
    return !online;
  });

  driver_test().RunInEnvironmentTypeContext([](VsockUsbEnvironment& env) {
    env.fake_usb_->fake_endpoint(kBulkOutEndpoint).set_defer_cancel_all(true);
  });

  auto callback1 = SetupCallback(2);
  driver_test().runtime().RunUntil([&] {
    bool deferred = false;
    driver_test().RunInEnvironmentTypeContext([&](VsockUsbEnvironment& env) {
      deferred = env.fake_usb_->fake_endpoint(kBulkOutEndpoint).has_deferred_cancel_all();
    });
    return deferred;
  });
  driver_test().runtime().RunUntilIdle();
  EXPECT_FALSE(callback1->PopSocket().has_value());

  driver_test().RunInEnvironmentTypeContext([](VsockUsbEnvironment& env) {
    env.fake_usb_->fake_endpoint(kBulkOutEndpoint).ReleaseDeferredCancelAll();
  });

  zx::socket socket1 = WaitForSocket(*callback1);
  ASSERT_TRUE(socket1.is_valid());
  const uint64_t link_id_2 = callback1->last_link_id();
  EXPECT_GT(link_id_2, link_id_1);
  driver_test().RunInDriverContext(
      [](VsockUsb& driver) { EXPECT_EQ(driver.ActiveMtu(), VsockUsb::kDefaultMtu); });
  wait_bulk_out_sizes(VsockUsb::kDefaultMtu);

  // Stale Link 1 SetTransferMtu must not resize Link 2.
  {
    auto res = client_->SetTransferMtu(link_id_1, VsockUsb::kScatterGatherMtu);
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), ZX_ERR_BAD_STATE);
  }
  driver_test().RunInDriverContext(
      [](VsockUsb& driver) { EXPECT_EQ(driver.ActiveMtu(), VsockUsb::kDefaultMtu); });
  wait_bulk_out_sizes(VsockUsb::kDefaultMtu);

  // Reconfiguring USB also invalidates Link 2's ID for Link 3 on the same callback.
  UnconfigureDevice();
  ConfigureDevice();
  zx::socket socket2 = WaitForSocket(*callback1);
  ASSERT_TRUE(socket2.is_valid());
  const uint64_t link_id_3 = callback1->last_link_id();
  EXPECT_GT(link_id_3, link_id_2);
  {
    auto res = client_->SetTransferMtu(link_id_2, VsockUsb::kScatterGatherMtu);
    ASSERT_TRUE(res.ok()) << res.FormatDescription();
    ASSERT_TRUE(res->is_error());
    EXPECT_EQ(res->error_value(), ZX_ERR_BAD_STATE);
  }
  SetTransferMtu(link_id_3, VsockUsb::kScatterGatherMtu);
  wait_bulk_out_sizes(VsockUsb::kScatterGatherMtu);

  UnconfigureDevice();
}

TEST_F(VsockUsbDeferredStartTest, ShrinkMtuClampsTxThresholdToPendingPacket) {
  StartDriverWithSetup([](VsockUsbEnvironment& env) {
    env.out_supports_sg_ = true;
    env.in_supports_sg_ = true;
  });

  ConfigureDevice();
  auto callback = SetupCallback(1);
  zx::socket socket = WaitForSocket(*callback);
  ASSERT_TRUE(socket.is_valid());
  const uint64_t link_id = callback->last_link_id();

  SetTransferMtu(link_id, VsockUsb::kScatterGatherMtu);

  // Fill the datagram socket with 8 x 32 KiB packets and park a 9th 32 KiB packet in
  // socket_out_queue_.
  constexpr size_t kDatagramCount = 9;
  std::vector<std::vector<uint8_t>> payloads;
  payloads.reserve(kDatagramCount);
  for (size_t i = 0; i < kDatagramCount; ++i) {
    std::vector<uint8_t> payload(VsockUsb::kScatterGatherMtu, static_cast<uint8_t>(0x30 + i));
    ASSERT_TRUE(SendTx(payload.data(), payload.size()));
    payloads.push_back(std::move(payload));
  }

  driver_test().runtime().RunUntil([&] {
    bool parked = false;
    driver_test().RunInDriverContext(
        [&](VsockUsb& driver) { parked = VsockUsbTestHelper::WritesWaitingAndParked(driver); });
    return parked;
  });

  // Shrinking active_mtu_ to 1024 B while a 32 KiB packet is queued must keep tx_threshold clamped
  // at 32 KiB so ZX_SOCKET_WRITE_THRESHOLD stays deasserted and does not busy-spin.
  SetTransferMtu(link_id, VsockUsb::kDefaultMtu);
  driver_test().RunInDriverContext([](VsockUsb& driver) {
    EXPECT_EQ(driver.ActiveMtu(), VsockUsb::kDefaultMtu);
    EXPECT_EQ(VsockUsbTestHelper::SocketTxThreshold(driver), VsockUsb::kScatterGatherMtu);
    const zx_signals_t signals = VsockUsbTestHelper::SocketSignals(driver);
    EXPECT_NE(signals & ZX_SOCKET_WRITABLE, 0u);
    EXPECT_EQ(signals & ZX_SOCKET_WRITE_THRESHOLD, 0u);
    EXPECT_TRUE(VsockUsbTestHelper::WritesWaitingAndParked(driver));
  });

  // Draining all queued 32 KiB datagrams must lower tx_threshold back to active_mtu_ (1024 B).
  for (const auto& payload : payloads) {
    ASSERT_TRUE(SocketReadExpect(&socket, payload.data(), payload.size()));
  }
  driver_test().runtime().RunUntil([&] {
    size_t threshold = 0;
    driver_test().RunInDriverContext(
        [&](VsockUsb& driver) { threshold = VsockUsbTestHelper::SocketTxThreshold(driver); });
    return threshold == VsockUsb::kDefaultMtu;
  });

  UnconfigureDevice();
}
// NOLINTEND(readability-container-data-pointer)
// NOLINTEND(readability-convert-member-functions-to-static)
// NOLINTEND(misc-use-anonymous-namespace)
