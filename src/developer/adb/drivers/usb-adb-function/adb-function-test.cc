// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "adb-function.h"

#include <fidl/fuchsia.hardware.adb/cpp/fidl.h>
#include <lib/async-loop/default.h>
#include <lib/async/cpp/task.h>
#include <lib/async/default.h>
#include <lib/driver/outgoing/cpp/outgoing_directory.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/fidl/cpp/wire/status.h>
#include <lib/fit/defer.h>
#include <lib/inspect/testing/cpp/inspect.h>
#include <lib/sync/cpp/completion.h>
#include <lib/zx/result.h>
#include <zircon/compiler.h>

#include <algorithm>
#include <atomic>
#include <cstring>
#include <mutex>
#include <optional>
#include <queue>
#include <set>
#include <utility>
#include <vector>

#include <gtest/gtest.h>
#include <usb-inspect/usb-inspect-test-helper.h>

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
  static bool DisableEndpointsCompleted(const UsbAdbDevice& device) {
    return device.DisableEndpointsCompleted();
  }
  static uint32_t PendingDisableEndpoints(const UsbAdbDevice& device) {
    return device.pending_disable_endpoints_;
  }
  static inspect::Inspector GetInspector(UsbAdbDevice& device) {
    if (device.component_inspector_.has_value()) {
      return device.component_inspector_->inspector();
    }
    return {};
  }
};

static constexpr uint32_t kBulkOutEp = 1;
static constexpr uint32_t kBulkInEp = 2;

class AdbFakeUsb
    : public fake_usb_endpoint::FakeUsbFidlProvider<fuchsia_hardware_usb_function::UsbFunction,
                                                    fake_usb_endpoint::FakeEndpoint> {
 public:
  using Base = fake_usb_endpoint::FakeUsbFidlProvider<fuchsia_hardware_usb_function::UsbFunction,
                                                      fake_usb_endpoint::FakeEndpoint>;
  explicit AdbFakeUsb(async_dispatcher_t* dispatcher) : Base(dispatcher), dispatcher_(dispatcher) {}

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

    size_t valid_endpoints = 0;
    size_t count = std::min(request.endpoints().size(), response.endpoint_addrs().size());
    for (size_t i = 0; i < count; i++) {
      if (request.endpoints()[i].endpoint().is_valid()) {
        valid_endpoints++;
        uint8_t addr = response.endpoint_addrs()[i];
        fake_endpoint(addr).Connect(dispatcher_, std::move(request.endpoints()[i].endpoint()));
        std::lock_guard<std::mutex> _(lock_);
        bound_endpoints_.insert(addr);
      }
    }
    {
      std::lock_guard<std::mutex> _(lock_);
      alloc_resources_valid_endpoints_ = valid_endpoints;
    }

    completer.Reply(fit::ok(std::move(response)));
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
    zx_status_t status = ZX_OK;
    {
      std::lock_guard<std::mutex> _(lock_);
      connected_endpoints_.push_back(request.ep_addr());
      endpoint_ops_.push_back({EndpointOpKind::kConnect, request.ep_addr()});
      if (bound_endpoints_.contains(request.ep_addr())) {
        status = ZX_ERR_ALREADY_BOUND;
      } else if (fail_connect_to_endpoint_addr_.has_value() &&
                 *fail_connect_to_endpoint_addr_ == request.ep_addr()) {
        status = ZX_ERR_NO_RESOURCES;
      } else {
        bound_endpoints_.insert(request.ep_addr());
      }
    }
    if (status != ZX_OK) {
      completer.Reply(fit::error(status));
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
    zx_status_t status = ZX_OK;
    {
      std::lock_guard<std::mutex> _(lock_);
      disconnected_endpoints_.push_back(ep_addr);
      endpoint_ops_.push_back({EndpointOpKind::kDisconnect, ep_addr});
      if (fail_disconnect_endpoint_addr_.has_value() &&
          *fail_disconnect_endpoint_addr_ == ep_addr) {
        status = fail_disconnect_endpoint_status_;
      } else {
        bound_endpoints_.erase(ep_addr);
      }
    }
    if (status != ZX_OK) {
      completer.Reply(fit::error(status));
      return;
    }
    fake_endpoint(ep_addr).Disconnect();
    completer.Reply(fit::ok());
  }

  size_t alloc_resources_valid_endpoints() const {
    std::lock_guard<std::mutex> _(lock_);
    return alloc_resources_valid_endpoints_;
  }
  size_t bound_endpoint_count() const {
    std::lock_guard<std::mutex> _(lock_);
    return bound_endpoints_.size();
  }
  std::vector<uint8_t> connected_endpoints() const {
    std::lock_guard<std::mutex> _(lock_);
    return connected_endpoints_;
  }
  void clear_connected_endpoints() {
    std::lock_guard<std::mutex> _(lock_);
    connected_endpoints_.clear();
  }
  std::vector<uint8_t> disconnected_endpoints() const {
    std::lock_guard<std::mutex> _(lock_);
    return disconnected_endpoints_;
  }
  void clear_disconnected_endpoints() {
    std::lock_guard<std::mutex> _(lock_);
    disconnected_endpoints_.clear();
  }
  std::vector<EndpointOp> endpoint_ops() const {
    std::lock_guard<std::mutex> _(lock_);
    return endpoint_ops_;
  }
  void clear_endpoint_ops() {
    std::lock_guard<std::mutex> _(lock_);
    endpoint_ops_.clear();
  }
  void set_fail_connect_to_endpoint_addr(std::optional<uint8_t> ep_addr) {
    std::lock_guard<std::mutex> _(lock_);
    fail_connect_to_endpoint_addr_ = ep_addr;
  }
  void set_fail_disconnect_endpoint_addr(std::optional<uint8_t> ep_addr,
                                         zx_status_t status = ZX_ERR_IO) {
    std::lock_guard<std::mutex> _(lock_);
    fail_disconnect_endpoint_addr_ = ep_addr;
    fail_disconnect_endpoint_status_ = status;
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
      std::lock_guard<std::mutex> _(lock_);
      disabled_endpoints_.push_back(request.endpoint_address());
      if (hold_disable_endpoint_) {
        delayed_disable_endpoints_.emplace_back(request.endpoint_address(), completer.ToAsync());
        return;
      }
    }
    this->fake_endpoint(request.endpoint_address()).DisableAndCancelAll();
    completer.Reply(fit::ok());
  }

  void ReleaseDisableEndpoints() {
    std::vector<
        std::pair<uint8_t, fidl::internal::NaturalCompleter<
                               fuchsia_hardware_usb_function::UsbFunction::DisableEndpoint>::Async>>
        delayed;
    {
      std::lock_guard<std::mutex> _(lock_);
      delayed = std::move(delayed_disable_endpoints_);
      delayed_disable_endpoints_.clear();
    }
    for (auto& [ep_addr, completer] : delayed) {
      this->fake_endpoint(ep_addr).DisableAndCancelAll();
      completer.Reply(fit::ok());
    }
  }

  void ReleaseOneDisableEndpoint() {
    std::optional<
        std::pair<uint8_t, fidl::internal::NaturalCompleter<
                               fuchsia_hardware_usb_function::UsbFunction::DisableEndpoint>::Async>>
        delayed;
    {
      std::lock_guard<std::mutex> _(lock_);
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

  void set_hold_disable_endpoint(bool hold) {
    std::lock_guard<std::mutex> _(lock_);
    hold_disable_endpoint_ = hold;
  }

  std::vector<uint8_t> disabled_endpoints() const {
    std::lock_guard<std::mutex> _(lock_);
    return disabled_endpoints_;
  }
  void clear_disabled_endpoints() {
    std::lock_guard<std::mutex> _(lock_);
    disabled_endpoints_.clear();
  }

  void ConfigureEndpoint(
      fidl::Request<fuchsia_hardware_usb_function::UsbFunction::ConfigureEndpoint>& request,
      fidl::internal::NaturalCompleter<
          fuchsia_hardware_usb_function::UsbFunction::ConfigureEndpoint>::Sync& completer)
      override {
    {
      std::lock_guard<std::mutex> _(lock_);
      endpoints_bound_at_configure_.emplace_back(
          request.endpoint_address(), bound_endpoints_.contains(request.endpoint_address()));
    }
    Base::ConfigureEndpoint(request, completer);
  }

  std::vector<std::pair<uint8_t, bool>> endpoints_bound_at_configure() const {
    std::lock_guard<std::mutex> _(lock_);
    return endpoints_bound_at_configure_;
  }
  void clear_endpoints_bound_at_configure() {
    std::lock_guard<std::mutex> _(lock_);
    endpoints_bound_at_configure_.clear();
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
  std::optional<uint8_t> fail_connect_to_endpoint_addr_ __TA_GUARDED(lock_);
  std::optional<uint8_t> fail_disconnect_endpoint_addr_ __TA_GUARDED(lock_);
  zx_status_t fail_disconnect_endpoint_status_ __TA_GUARDED(lock_) = ZX_OK;
  std::vector<std::pair<uint8_t, bool>> endpoints_bound_at_configure_ __TA_GUARDED(lock_);
  bool hold_disable_endpoint_ __TA_GUARDED(lock_) = false;
  std::vector<
      std::pair<uint8_t, fidl::internal::NaturalCompleter<
                             fuchsia_hardware_usb_function::UsbFunction::DisableEndpoint>::Async>>
      delayed_disable_endpoints_ __TA_GUARDED(lock_);
  bool omit_endpoints_ __TA_GUARDED(lock_) = false;
  bool deconfigured_ __TA_GUARDED(lock_) = false;
  size_t deconfigure_count_ __TA_GUARDED(lock_) = 0;
  bool configured_ __TA_GUARDED(lock_) = false;
  size_t alloc_resources_valid_endpoints_ __TA_GUARDED(lock_) = 0;
  std::set<uint8_t> bound_endpoints_ __TA_GUARDED(lock_);
  std::vector<uint8_t> connected_endpoints_ __TA_GUARDED(lock_);
  std::vector<uint8_t> disconnected_endpoints_ __TA_GUARDED(lock_);
  std::vector<EndpointOp> endpoint_ops_ __TA_GUARDED(lock_);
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

  std::optional<AdbFakeUsb> fake_dev_;
  fidl::ServerBindingGroup<fuchsia_hardware_usb_function::UsbFunction> usb_function_bindings_;
  zx_status_t alloc_resources_status_ = ZX_OK;
  zx_status_t configure_status_ = ZX_OK;
  bool omit_endpoints_ = false;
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
  struct AdbClientEndpoints {
    fidl::ClientEnd<fadb::UsbAdbImpl> interface;
    fidl::ClientEnd<fuchsia_hardware_usb_endpoint::Endpoint> bulk_out;
    fidl::ClientEnd<fuchsia_hardware_usb_endpoint::Endpoint> bulk_in;
  };

  void ReadInspect(const inspect::Inspector& inspector) {
    hierarchy_ = usb_inspect::ReadHierarchyFromInspector(inspector);
  }
  const inspect::Hierarchy& hierarchy() const { return *hierarchy_; }

  std::optional<inspect::Hierarchy> hierarchy_;

  fidl::WireResult<fadb::Device::StartAdb> CallStartAdb(
      AdbClientEndpoints* out_endpoints = nullptr) {
    auto [client_end, server_end] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
    auto [bulk_out_client, bulk_out_server] =
        fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    auto [bulk_in_client, bulk_in_server] =
        fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    if (out_endpoints != nullptr) {
      out_endpoints->interface = std::move(client_end);
      out_endpoints->bulk_out = std::move(bulk_out_client);
      out_endpoints->bulk_in = std::move(bulk_in_client);
    } else {
      bulk_out_clients_.push_back(std::move(bulk_out_client));
      bulk_in_clients_.push_back(std::move(bulk_in_client));
    }
    return client_->StartAdb(std::move(server_end), std::move(bulk_out_server),
                             std::move(bulk_in_server));
  }

  fidl::WireSyncClient<fadb::UsbAdbImpl> StartAdbClient() {
    AdbClientEndpoints eps;
    auto result = CallStartAdb(&eps);
    EXPECT_TRUE(result.ok());
    EXPECT_TRUE(result->is_ok());
    bulk_out_clients_.push_back(std::move(eps.bulk_out));
    bulk_in_clients_.push_back(std::move(eps.bulk_in));
    return fidl::WireSyncClient<fadb::UsbAdbImpl>(std::move(eps.interface));
  }

  fidl::WireSyncClient<fadb::UsbAdbImpl> NormalStartAdb() {
    auto usb_impl = StartAdbClient();
    WaitConfigured();
    EnableUsb();
    return usb_impl;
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
    bulk_out_clients_.clear();
    bulk_in_clients_.clear();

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

    WaitForState(State::kOnline);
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
    driver_test_.runtime().RunUntil([&]() {
      bool has_pending = false;
      driver_test_.RunInDriverContext(
          [&](UsbAdbDevice& dev) { has_pending = UsbAdbTestHelper::has_pending_start_adb(dev); });
      return has_pending;
    });
  }

  void WaitEndpointsClosed(const zx::channel& bulk_out, const zx::channel& bulk_in) {
    driver_test_.runtime().RunUntil([&]() {
      return bulk_out.wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite_past(), nullptr) ==
                 ZX_OK &&
             bulk_in.wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite_past(), nullptr) == ZX_OK;
    });
  }

  bool HasFunctionEvent(const inspect::Inspector& inspector, const std::string& expected_event) {
    ReadInspect(inspector);
    const auto* event_history = hierarchy().GetByPath({"usb-adb-function", "event_history"});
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
  }

  bool HasFunctionEvent(const std::string& expected_event) {
    inspect::Inspector inspector;
    driver_test_.RunInDriverContext(
        [&](UsbAdbDevice& dev) { inspector = UsbAdbTestHelper::GetInspector(dev); });
    return HasFunctionEvent(inspector, expected_event);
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

  fdf_testing::BackgroundDriverTest<UsbAdbTestConfig> driver_test_;
  fidl::WireSyncClient<fadb::Device> client_;
  fidl::SyncClient<fuchsia_hardware_usb_function::UsbFunctionInterface> iface_client_;
  std::vector<fidl::ClientEnd<fuchsia_hardware_usb_endpoint::Endpoint>> bulk_out_clients_;
  std::vector<fidl::ClientEnd<fuchsia_hardware_usb_endpoint::Endpoint>> bulk_in_clients_;
  bool driver_stopped_ = false;
};

TEST_F(UsbAdbTest, StartStop) {
  auto usb_impl = StartAdbClient();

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

  handler.expected_statuses_.emplace(0);

  ExpectHandleOneEventSafe(usb_impl, handler);

  usb_impl = {};

  driver_test_.runtime().RunUntil([&] { return set_configured_finished.load(); });

  SafeStopDriver();
}

TEST_F(UsbAdbTest, StartAdbForwardsEndpointsToFunction) {
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    EXPECT_EQ(env.fake_dev_->alloc_resources_valid_endpoints(), 0u);
    EXPECT_EQ(env.fake_dev_->bound_endpoint_count(), 0u);
    EXPECT_TRUE(env.fake_dev_->endpoint_ops().empty());
  });

  AdbClientEndpoints eps;
  auto result = CallStartAdb(&eps);
  ASSERT_TRUE(result.ok());
  ASSERT_TRUE(result->is_ok());

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    auto connected = env.fake_dev_->connected_endpoints();
    ASSERT_EQ(connected.size(), 2u);
    EXPECT_EQ(connected[0], kBulkOutEp);
    EXPECT_EQ(connected[1], kBulkInEp);
    std::vector<AdbFakeUsb::EndpointOp> expected_ops = {
        {AdbFakeUsb::EndpointOpKind::kConnect, kBulkOutEp},
        {AdbFakeUsb::EndpointOpKind::kConnect, kBulkInEp},
    };
    EXPECT_EQ(env.fake_dev_->endpoint_ops(), expected_ops);
  });

  WaitConfigured();
  EnableUsb();

  // Verify the client ends are connected directly to the fake endpoints by registering a VMO on
  // each endpoint channel.
  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> bulk_out(std::move(eps.bulk_out));
  fidl::SyncClient<fuchsia_hardware_usb_endpoint::Endpoint> bulk_in(std::move(eps.bulk_in));

  std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> out_vmos;
  out_vmos.emplace_back(std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(1).size(4096)));
  auto out_reg = bulk_out->RegisterVmos({std::move(out_vmos)});
  ASSERT_TRUE(out_reg.is_ok());
  EXPECT_EQ(out_reg->vmos().size(), 1u);

  std::vector<fuchsia_hardware_usb_endpoint::VmoInfo> in_vmos;
  in_vmos.emplace_back(std::move(fuchsia_hardware_usb_endpoint::VmoInfo().id(2).size(4096)));
  auto in_reg = bulk_in->RegisterVmos({std::move(in_vmos)});
  ASSERT_TRUE(in_reg.is_ok());
  EXPECT_EQ(in_reg->vmos().size(), 1u);

  SafeStopDriver();
}

TEST_F(UsbAdbTest, StartAdbRejectsInvalidHandles) {
  {
    auto [bulk_out_client, bulk_out_server] =
        fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    auto [bulk_in_client, bulk_in_server] =
        fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    auto result = client_->StartAdb(fidl::ServerEnd<fadb::UsbAdbImpl>{}, std::move(bulk_out_server),
                                    std::move(bulk_in_server));
    EXPECT_FALSE(result.ok());
    EXPECT_EQ(result.status(), ZX_ERR_INVALID_ARGS);
  }
  {
    auto [client_end, server_end] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
    auto [bulk_in_client, bulk_in_server] =
        fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    auto result = client_->StartAdb(std::move(server_end),
                                    fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint>{},
                                    std::move(bulk_in_server));
    EXPECT_FALSE(result.ok());
    EXPECT_EQ(result.status(), ZX_ERR_INVALID_ARGS);
  }
  {
    auto [client_end, server_end] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
    auto [bulk_out_client, bulk_out_server] =
        fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
    auto result = client_->StartAdb(std::move(server_end), std::move(bulk_out_server),
                                    fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint>{});
    EXPECT_FALSE(result.ok());
    EXPECT_EQ(result.status(), ZX_ERR_INVALID_ARGS);
  }

  SafeStopDriver();
}

TEST_F(UsbAdbTest, StartAdbPropagatesConnectToEndpointError) {
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->clear_endpoint_ops();
    env.fake_dev_->set_fail_connect_to_endpoint_addr(kBulkOutEp);
  });
  {
    auto result = CallStartAdb();
    ASSERT_TRUE(result.ok());
    ASSERT_TRUE(result->is_error());
    EXPECT_EQ(result->error_value(), ZX_ERR_NO_RESOURCES);
  }

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->clear_connected_endpoints();
    env.fake_dev_->clear_disconnected_endpoints();
    env.fake_dev_->clear_endpoint_ops();
    env.fake_dev_->set_fail_connect_to_endpoint_addr(kBulkInEp);
  });
  {
    AdbClientEndpoints eps;
    auto result = CallStartAdb(&eps);
    ASSERT_TRUE(result.ok());
    ASSERT_TRUE(result->is_error());
    EXPECT_EQ(result->error_value(), ZX_ERR_NO_RESOURCES);
    driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
      std::vector<AdbFakeUsb::EndpointOp> expected_ops = {
          {AdbFakeUsb::EndpointOpKind::kConnect, kBulkOutEp},
          {AdbFakeUsb::EndpointOpKind::kConnect, kBulkInEp},
          {AdbFakeUsb::EndpointOpKind::kDisconnect, kBulkOutEp},
      };
      EXPECT_EQ(env.fake_dev_->endpoint_ops(), expected_ops);
      EXPECT_EQ(env.fake_dev_->bound_endpoint_count(), 0u);
    });
    WaitEndpointsClosed(eps.bulk_out.channel(), eps.bulk_in.channel());
  }

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->set_fail_connect_to_endpoint_addr(std::nullopt);
  });
  auto result = CallStartAdb();
  ASSERT_TRUE(result.ok());
  EXPECT_TRUE(result->is_ok());

  SafeStopDriver();
}

TEST_F(UsbAdbTest, VerifyInspect) {
  auto usb_impl = NormalStartAdb();

  // Fetch inspector from driver
  inspect::Inspector inspector;
  driver_test_.RunInDriverContext(
      [&](UsbAdbDevice& dev) { inspector = UsbAdbTestHelper::GetInspector(dev); });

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

  // Verify endpoint connection boolean properties
  const auto* bulk_out_connected_prop =
      root_node->node().get_property<inspect::BoolPropertyValue>("bulk_out_connected");
  ASSERT_NE(nullptr, bulk_out_connected_prop);
  EXPECT_TRUE(bulk_out_connected_prop->value());
  const auto* bulk_in_connected_prop =
      root_node->node().get_property<inspect::BoolPropertyValue>("bulk_in_connected");
  ASSERT_NE(nullptr, bulk_in_connected_prop);
  EXPECT_TRUE(bulk_in_connected_prop->value());

  // Verify function-level lifecycle events are logged under usb-adb-function/event_history
  auto* event_history = this->hierarchy().GetByPath({"usb-adb-function", "event_history"});
  ASSERT_NE(nullptr, event_history);
  EXPECT_GT(event_history->children().size(), 0u);

  usb_impl = {};
}

TEST_F(UsbAdbTest, StartAdbTwiceFails) {
  auto usb_impl = NormalStartAdb();

  // Try to start ADB again with a new channel. It should fail with ZX_ERR_ALREADY_BOUND.
  auto result = CallStartAdb();
  ASSERT_TRUE(result.ok());
  ASSERT_TRUE(result->is_error());
  EXPECT_EQ(result->error_value(), ZX_ERR_ALREADY_BOUND);
}

TEST_F(UsbAdbTest, TeardownWhileRequestsPending) {
  auto usb_impl = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  // Hold DisableEndpoint so the driver remains in kStoppingForReconnect.
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->set_hold_disable_endpoint(true); });

  // Initiate disconnect/reset while hold is active to set up pending DisableEndpoint calls.
  usb_impl = {};
  iface_client_ = {};

  WaitForState(State::kStoppingForReconnect);

  // Verify the driver is waiting for DisableEndpoint and in stopping state:
  driver_test_.RunInDriverContext([&](UsbAdbDevice& dev) {
    EXPECT_FALSE(UsbAdbTestHelper::DisableEndpointsCompleted(dev));
    EXPECT_EQ(UsbAdbTestHelper::state(dev), State::kStoppingForReconnect);
  });

  // Release DisableEndpoint so the driver receives the completion callbacks during unbind.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->set_hold_disable_endpoint(false);
    env.fake_dev_->ReleaseDisableEndpoints();
  });

  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, InspectStateTransitions) {
  auto check_inspect_state = [&](const std::string& expected_state, bool expected_online,
                                 bool expected_endpoints_connected) {
    inspect::Inspector inspector;
    driver_test_.RunInDriverContext(
        [&](UsbAdbDevice& dev) { inspector = UsbAdbTestHelper::GetInspector(dev); });
    ASSERT_NO_FATAL_FAILURE(ReadInspect(inspector));
    const auto* root_node = this->hierarchy().GetByPath({"usb-adb-function"});
    ASSERT_NE(nullptr, root_node);
    const auto* state_prop = root_node->node().get_property<inspect::StringPropertyValue>("state");
    ASSERT_NE(nullptr, state_prop);
    EXPECT_EQ(expected_state, state_prop->value());
    const auto* online_prop = root_node->node().get_property<inspect::BoolPropertyValue>("online");
    ASSERT_NE(nullptr, online_prop);
    EXPECT_EQ(expected_online, online_prop->value());
    const auto* bulk_out_prop =
        root_node->node().get_property<inspect::BoolPropertyValue>("bulk_out_connected");
    ASSERT_NE(nullptr, bulk_out_prop);
    EXPECT_EQ(expected_endpoints_connected, bulk_out_prop->value());
    const auto* bulk_in_prop =
        root_node->node().get_property<inspect::BoolPropertyValue>("bulk_in_connected");
    ASSERT_NE(nullptr, bulk_in_prop);
    EXPECT_EQ(expected_endpoints_connected, bulk_in_prop->value());
  };

  ASSERT_NO_FATAL_FAILURE(check_inspect_state("kAwaitingUsbConnection", false, false));

  auto usb_impl = NormalStartAdb();
  ASSERT_NO_FATAL_FAILURE(check_inspect_state("kOnline", true, true));

  ASSERT_TRUE(iface_client_
                  ->SetConfigured({{
                      .configured = false,
                      .speed = fdescriptor::UsbSpeed::kHigh,
                  }})
                  .is_ok());
  WaitForState(State::kAwaitingUsbConnection);
  ASSERT_NO_FATAL_FAILURE(check_inspect_state("kAwaitingUsbConnection", false, true));

  auto stop_res = client_->StopAdb();
  ASSERT_TRUE(stop_res.ok());
  EXPECT_TRUE(stop_res->is_ok());
  ASSERT_NO_FATAL_FAILURE(check_inspect_state("kAwaitingUsbConnection", false, false));

  usb_impl = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, InspectLifecycleEvents) {
  auto expect_lifecycle_event = [&](const std::string& expected_event) {
    EXPECT_TRUE(HasFunctionEvent(expected_event))
        << "Missing event '" << expected_event << "' in usb-adb-function/event_history";
  };

  // 1. StartAdb logs "adb_client_connected" and endpoint connection events; configuring USB logs
  // "SetConfigured(true)".
  auto usb_impl = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);
  ASSERT_NO_FATAL_FAILURE(expect_lifecycle_event("adb_client_connected"));
  ASSERT_NO_FATAL_FAILURE(
      expect_lifecycle_event("endpoint_connection_changed: bulk_out=connected"));
  ASSERT_NO_FATAL_FAILURE(expect_lifecycle_event("endpoint_connection_changed: bulk_in=connected"));
  ASSERT_NO_FATAL_FAILURE(expect_lifecycle_event("SetConfigured(true)"));

  // 2. SetConfigured(false) while kOnline logs unconfigure milestones on the function node while
  // keeping caller-owned endpoints connected.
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
    const auto* bulk_out_prop =
        adb_node->node().get_property<inspect::BoolPropertyValue>("bulk_out_connected");
    ASSERT_NE(bulk_out_prop, nullptr);
    EXPECT_TRUE(bulk_out_prop->value());
    const auto* bulk_in_prop =
        adb_node->node().get_property<inspect::BoolPropertyValue>("bulk_in_connected");
    ASSERT_NE(bulk_in_prop, nullptr);
    EXPECT_TRUE(bulk_in_prop->value());
    const auto* true_cnt =
        adb_node->node().get_property<inspect::UintPropertyValue>("set_configured_true_count");
    ASSERT_NE(true_cnt, nullptr);
    EXPECT_EQ(true_cnt->value(), 1u);
    const auto* false_cnt =
        adb_node->node().get_property<inspect::UintPropertyValue>("set_configured_false_count");
    ASSERT_NE(false_cnt, nullptr);
    EXPECT_EQ(false_cnt->value(), 1u);
  }

  // 3. StopAdb while kOnline logs both "adb_client_disconnected: StopAdb" and "reset_usb_on_stop",
  // and logs endpoint disconnection events once endpoints disconnect.
  // SetConfigured(false) in step 2 keeps both usb_function_binding_ and adb_binding_ bound,
  // so drain the offline status event and re-enable USB on the existing bindings.
  handler.expected_statuses_.emplace(fadb::StatusFlags(0));
  ExpectHandleOneEventSafe(usb_impl, handler);
  EnableUsb();
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  // Hold DisableEndpoint briefly so we also exercise connecting a new ADB client while stopping for
  // reconnect ("adb_client_connected_during_stop").
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->set_hold_disable_endpoint(true); });

  std::atomic<bool> stop_done = false;
  auto dev_client_end = client_.TakeClientEnd();
  fidl::WireClient async_client(std::move(dev_client_end),
                                fdf::Dispatcher::GetCurrent()->async_dispatcher());
  async_client->StopAdb().ThenExactlyOnce([&](auto& result) {
    auto done = fit::defer([&]() { stop_done = true; });
    EXPECT_TRUE(result.ok());
    if (result.ok()) {
      EXPECT_TRUE(result->is_ok());
    }
  });
  WaitForState(State::kStoppingForReconnect);
  ASSERT_NO_FATAL_FAILURE(expect_lifecycle_event("adb_client_disconnected: StopAdb"));
  ASSERT_NO_FATAL_FAILURE(expect_lifecycle_event("reset_usb_on_stop"));

  auto [client_end_during_stop, server_end_during_stop] =
      fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  auto [bulk_out_during_stop, bulk_out_server_during_stop] =
      fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto [bulk_in_during_stop, bulk_in_server_during_stop] =
      fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  bulk_out_clients_.push_back(std::move(bulk_out_during_stop));
  bulk_in_clients_.push_back(std::move(bulk_in_during_stop));
  std::atomic<bool> start_during_stop_done = false;
  async_client
      ->StartAdb(std::move(server_end_during_stop), std::move(bulk_out_server_during_stop),
                 std::move(bulk_in_server_during_stop))
      .ThenExactlyOnce([&](auto& result) {
        auto done = fit::defer([&]() { start_during_stop_done = true; });
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          EXPECT_TRUE(result->is_ok());
        }
      });
  driver_test_.runtime().RunUntil(
      [&]() { return HasFunctionEvent("adb_client_connected_during_stop"); });
  ASSERT_NO_FATAL_FAILURE(expect_lifecycle_event("adb_client_connected_during_stop"));
  EXPECT_FALSE(start_during_stop_done.load());

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->set_hold_disable_endpoint(false);
    env.fake_dev_->ReleaseDisableEndpoints();
  });
  driver_test_.runtime().RunUntil(
      [&]() { return stop_done.load() && start_during_stop_done.load(); });
  WaitForState(State::kAwaitingUsbConnection);
  ASSERT_NO_FATAL_FAILURE(
      expect_lifecycle_event("endpoint_connection_changed: bulk_out=disconnected"));
  ASSERT_NO_FATAL_FAILURE(
      expect_lifecycle_event("endpoint_connection_changed: bulk_in=disconnected"));
  async_client = {};
  client_.Bind(*driver_test_.Connect<fadb::Service::Adb>());
  client_end_during_stop.reset();
  driver_test_.runtime().RunUntil([&]() {
    bool bound = true;
    driver_test_.RunInDriverContext(
        [&](UsbAdbDevice& dev) { bound = UsbAdbTestHelper::has_adb_binding(dev); });
    return !bound;
  });

  // 4. Close iface_client_ while bound to verify "usb_function_disconnected: unbind", inject
  // Configure failure, and close usb_impl to verify "adb_client_disconnected: unbind" +
  // "restarting_usb_connection_failed".
  iface_client_ = {};
  usb_impl = NormalStartAdb();
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  iface_client_ = {};
  driver_test_.runtime().RunUntil(
      [&]() { return HasFunctionEvent("usb_function_disconnected: unbind"); });

  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->set_configure_status(ZX_ERR_BAD_STATE); });

  usb_impl = {};
  WaitForState(State::kAwaitingUsbConnection);
  ASSERT_NO_FATAL_FAILURE(expect_lifecycle_event("adb_client_disconnected: unbind"));
  ASSERT_NO_FATAL_FAILURE(expect_lifecycle_event("restarting_usb_connection_failed"));

  // 5. Stopping the driver logs "driver_stopped".
  inspect::Inspector inspector;
  driver_test_.RunInDriverContext(
      [&](UsbAdbDevice& dev) { inspector = UsbAdbTestHelper::GetInspector(dev); });
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
  EXPECT_TRUE(HasFunctionEvent(inspector, "driver_stopped"));
}

TEST_F(UsbAdbTest, StartAdbFailsWhileStopping) {
  driver_test_.RunInDriverContext(
      [](UsbAdbDevice& dev) { UsbAdbTestHelper::set_state(dev, State::kStoppingForUnbind); });

  auto result = CallStartAdb();
  EXPECT_TRUE(result.ok());
  EXPECT_TRUE(result->is_error());
  EXPECT_EQ(result->error_value(), ZX_ERR_BAD_STATE);

  driver_test_.RunInDriverContext(
      [](UsbAdbDevice& dev) { UsbAdbTestHelper::set_state(dev, State::kAwaitingUsbConnection); });
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST(UsbAdbStartTest, AllocResourcesFailureFailsGracefully) {
  fdf_testing::BackgroundDriverTest<UsbAdbTestConfig> driver_test;
  driver_test.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.set_alloc_resources_status(ZX_ERR_NO_RESOURCES); });

  zx::result<> start_result = driver_test.StartDriver();
  EXPECT_TRUE(start_result.is_error());
  EXPECT_EQ(start_result.status_value(), ZX_ERR_NO_RESOURCES);
  driver_test.runtime().RunUntilIdle();
}

TEST(UsbAdbStartTest, AllocResourcesInsufficientEndpointsFailsGracefully) {
  fdf_testing::BackgroundDriverTest<UsbAdbTestConfig> driver_test;
  driver_test.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.set_omit_endpoints(true); });

  zx::result<> start_result = driver_test.StartDriver();
  EXPECT_TRUE(start_result.is_error());
  EXPECT_EQ(start_result.status_value(), ZX_ERR_INTERNAL);
  driver_test.runtime().RunUntilIdle();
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
  // Verify that subsequent StopAdb() completes cleanly (returning zx::ok()) without hanging.
  auto stop_res = client_->StopAdb();
  ASSERT_TRUE(stop_res.ok());
  EXPECT_TRUE(stop_res->is_ok());

  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

// Verifies that if SetConfigured(true) arrives while the driver is stopping for reconnect
// (e.g. rapid host reconnect while DisableEndpoint is still completing), the driver records
// PostStopAction::kReconfigure and immediately re-enables endpoints and transitions to
// State::kOnline once the stopping cycle completes.
TEST_F(UsbAdbTest, SetConfiguredTrueDuringStoppingReconfiguresCleanly) {
  auto usb_impl = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  // 1. Hold DisableEndpoint so that the driver remains in State::kStoppingForReconnect.
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->set_hold_disable_endpoint(true); });

  EnsureIfaceBound();
  ASSERT_TRUE(iface_client_.is_valid());
  auto iface_client_end = iface_client_.TakeClientEnd();
  fidl::WireClient async_iface(std::move(iface_client_end),
                               fdf::Dispatcher::GetCurrent()->async_dispatcher());

  // 2. Disconnect USB: SetConfigured(false) asynchronously while DisableEndpoint is held.
  std::atomic<bool> unconfigured_done = false;
  async_iface->SetConfigured(false, fuchsia_hardware_usb_descriptor::wire::UsbSpeed::kFull)
      .ThenExactlyOnce([&](auto& result) {
        auto done = fit::defer([&]() { unconfigured_done = true; });
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          EXPECT_TRUE(result->is_ok());
        }
      });
  WaitForState(State::kStoppingForReconnect);
  EXPECT_FALSE(unconfigured_done.load());

  // 3. While still in kStoppingForReconnect, host reconnects: SetConfigured(true).
  std::atomic<bool> reconfigured_done = false;
  async_iface->SetConfigured(true, fuchsia_hardware_usb_descriptor::wire::UsbSpeed::kFull)
      .ThenExactlyOnce([&](auto& result) {
        auto done = fit::defer([&]() { reconfigured_done = true; });
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          EXPECT_TRUE(result->is_ok());
        }
      });
  driver_test_.runtime().RunUntil([&]() { return reconfigured_done.load(); });

  // 4. Release DisableEndpoint so the stopping process completes.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->set_hold_disable_endpoint(false);
    env.fake_dev_->ReleaseDisableEndpoints();
  });

  // 5. The driver should complete its stop and immediately transition to State::kOnline.
  WaitForState(State::kOnline);
  driver_test_.runtime().RunUntil([&]() { return unconfigured_done.load(); });
  async_iface = {};

  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

// Verifies that if SetConfigured(false) arrives after SetConfigured(true) while
// State::kStoppingForReconnect is active, post_stop_action_ resets to PostStopAction::kNone and
// the driver returns to State::kAwaitingUsbConnection instead of re-enabling endpoints.
TEST_F(UsbAdbTest, SetConfiguredFalseAfterTrueDuringStoppingCancelsReconfigure) {
  auto usb_impl = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->set_hold_disable_endpoint(true); });

  auto iface_client_end = iface_client_.TakeClientEnd();
  fidl::WireClient async_iface(std::move(iface_client_end),
                               fdf::Dispatcher::GetCurrent()->async_dispatcher());

  // 1. SetConfigured(false) moves the driver into kStoppingForReconnect and immediately sends
  // OnStatusChanged(0) before DisableEndpoint completes.
  std::atomic<bool> unconfigure1_done = false;
  async_iface->SetConfigured(false, fuchsia_hardware_usb_descriptor::wire::UsbSpeed::kHigh)
      .ThenExactlyOnce([&](auto& result) {
        auto done = fit::defer([&]() { unconfigure1_done = true; });
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          EXPECT_TRUE(result->is_ok());
        }
      });
  WaitForState(State::kStoppingForReconnect);
  EXPECT_FALSE(unconfigure1_done.load());
  handler.expected_statuses_.emplace(fadb::StatusFlags(0));
  ExpectHandleOneEventSafe(usb_impl, handler);

  // 2. Host sends SetConfigured(true) while stopping, queuing PostStopAction::kReconfigure.
  std::atomic<bool> reconfigure_done = false;
  async_iface->SetConfigured(true, fuchsia_hardware_usb_descriptor::wire::UsbSpeed::kHigh)
      .ThenExactlyOnce([&](auto& result) {
        auto done = fit::defer([&]() { reconfigure_done = true; });
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          EXPECT_TRUE(result->is_ok());
        }
      });
  driver_test_.runtime().RunUntil([&]() { return reconfigure_done.load(); });

  // 3. A second SetConfigured(false) arrives before DisableEndpoint finishes, resetting
  // post_stop_action_ back to PostStopAction::kNone and coalescing its completer.
  std::atomic<bool> unconfigure2_done = false;
  async_iface->SetConfigured(false, fuchsia_hardware_usb_descriptor::wire::UsbSpeed::kHigh)
      .ThenExactlyOnce([&](auto& result) {
        auto done = fit::defer([&]() { unconfigure2_done = true; });
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          EXPECT_TRUE(result->is_ok());
        }
      });
  driver_test_.runtime().RunUntilIdle();
  EXPECT_FALSE(unconfigure1_done.load());
  EXPECT_FALSE(unconfigure2_done.load());

  // 4. Release DisableEndpoint and verify the driver returns to kAwaitingUsbConnection without
  // re-enabling endpoints, calling Deconfigure(), or emitting extra status events.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->set_hold_disable_endpoint(false);
    env.fake_dev_->ReleaseDisableEndpoints();
  });
  driver_test_.runtime().RunUntil(
      [&]() { return unconfigure1_done.load() && unconfigure2_done.load(); });
  WaitForState(State::kAwaitingUsbConnection);
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_EQ(env.fake_dev_->deconfigure_count(), 0u); });
  driver_test_.RunInDriverContext([](UsbAdbDevice& dev) {
    EXPECT_EQ(UsbAdbTestHelper::state(dev), State::kAwaitingUsbConnection);
    EXPECT_TRUE(UsbAdbTestHelper::has_usb_function_binding(dev));
    EXPECT_TRUE(UsbAdbTestHelper::has_adb_binding(dev));
  });
  EXPECT_EQ(usb_impl.client_end().channel().wait_one(ZX_CHANNEL_READABLE, zx::time::infinite_past(),
                                                     nullptr),
            ZX_ERR_TIMED_OUT);

  usb_impl = {};
  async_iface = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}
// Verifies that SetConfigured(false) from usb-peripheral (e.g. on physical unplug or host reset)
// holds its FIDL completer until DisableEndpoint() finishes, does NOT call function_->Deconfigure()
// or StartUsb(), and keeps both usb_function_binding_ and adb_binding_ alive across reconnect.
TEST_F(UsbAdbTest, SetConfiguredFalseDoesNotDeconfigureFunctionAndKeepsAdbBound) {
  auto usb_impl = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->set_hold_disable_endpoint(true); });

  auto iface_client_end = iface_client_.TakeClientEnd();
  fidl::WireClient async_iface(std::move(iface_client_end),
                               fdf::Dispatcher::GetCurrent()->async_dispatcher());

  std::atomic<bool> set_configured_done = false;
  async_iface->SetConfigured(false, fuchsia_hardware_usb_descriptor::wire::UsbSpeed::kHigh)
      .ThenExactlyOnce([&](auto& result) {
        auto done = fit::defer([&]() { set_configured_done = true; });
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          EXPECT_TRUE(result->is_ok());
        }
      });

  WaitForState(State::kStoppingForReconnect);
  EXPECT_FALSE(set_configured_done.load());

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->set_hold_disable_endpoint(false);
    env.fake_dev_->ReleaseDisableEndpoints();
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
        auto done = fit::defer([&]() { reconfigured_done = true; });
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          EXPECT_TRUE(result->is_ok());
        }
      });
  driver_test_.runtime().RunUntil([&]() { return reconfigured_done.load(); });
  WaitForState(State::kOnline);

  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  async_iface = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

// Verifies the physical unplug race: if adbd calls StopAdb() slightly before usb-peripheral
// delivers SetConfigured(false), SetConfigured(false) coalesces cleanly into the active
// kStoppingForReconnect cycle without logging a warning or calling function_->Deconfigure().
TEST_F(UsbAdbTest, SetConfiguredFalseDuringStopAdbCoalescesWithoutDeconfigure) {
  auto usb_impl = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  // 1. Hold DisableEndpoint and simulate adbd calling StopAdb() before SetConfigured(false)
  // arrives.
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->set_hold_disable_endpoint(true); });

  auto dev_client_end = client_.TakeClientEnd();
  fidl::WireClient async_client(std::move(dev_client_end),
                                fdf::Dispatcher::GetCurrent()->async_dispatcher());
  std::atomic<bool> stop_adb_done = false;
  async_client->StopAdb().ThenExactlyOnce([&](auto& result) {
    auto done = fit::defer([&]() { stop_adb_done = true; });
    EXPECT_TRUE(result.ok());
    if (result.ok()) {
      EXPECT_TRUE(result->is_ok());
    }
  });

  WaitForState(State::kStoppingForReconnect);
  EXPECT_FALSE(stop_adb_done.load());

  // 2. Now SetConfigured(false) arrives from usb-peripheral while kStoppingForReconnect is active.
  auto iface_client_end = iface_client_.TakeClientEnd();
  fidl::WireClient async_iface(std::move(iface_client_end),
                               fdf::Dispatcher::GetCurrent()->async_dispatcher());
  std::atomic<bool> set_configured_done = false;
  async_iface->SetConfigured(false, fuchsia_hardware_usb_descriptor::wire::UsbSpeed::kHigh)
      .ThenExactlyOnce([&](auto& result) {
        auto done = fit::defer([&]() { set_configured_done = true; });
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          EXPECT_TRUE(result->is_ok());
        }
      });

  driver_test_.runtime().RunUntilIdle();
  EXPECT_FALSE(stop_adb_done.load());
  EXPECT_FALSE(set_configured_done.load());

  // 3. Release DisableEndpoint and verify both completers finish without calling Deconfigure().
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->set_hold_disable_endpoint(false);
    env.fake_dev_->ReleaseDisableEndpoints();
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
  // Part A: Bring USB online BEFORE calling StartAdb(), and verify that StartAdb() immediately
  // sends OnStatusChanged(kOnline) and connects the bulk endpoints.
  WaitConfigured();
  EnableUsb();
  WaitForState(State::kOnline);

  auto usb_impl1 = StartAdbClient();
  EventHandler handler1;
  handler1.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl1, handler1);

  // Part B: Hold DisableEndpoint, call StopAdb(), and immediately call StartAdb() with a new
  // channel while the driver is still in State::kStoppingForReconnect.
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
  handler1.expected_statuses_.emplace(fadb::StatusFlags(0));
  ExpectHandleOneEventSafe(usb_impl1, handler1);
  usb_impl1 = {};

  // Connect new ADB session while State::kStoppingForReconnect is still draining.
  auto [client_end2, server_end2] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  auto [bulk_out_client2, bulk_out_server2] =
      fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto [bulk_in_client2, bulk_in_server2] =
      fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  bulk_out_clients_.push_back(std::move(bulk_out_client2));
  bulk_in_clients_.push_back(std::move(bulk_in_client2));
  std::atomic<bool> start2_done = false;
  async_client
      ->StartAdb(std::move(server_end2), std::move(bulk_out_server2), std::move(bulk_in_server2))
      .ThenExactlyOnce([&](auto& result) {
        auto done = fit::defer([&]() { start2_done = true; });
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          EXPECT_TRUE(result->is_ok());
        }
      });
  driver_test_.runtime().RunUntilIdle();
  EXPECT_FALSE(start2_done.load());

  // Release DisableEndpoint so the stop completes, restarts USB (Deconfigure -> Configure), and
  // finishes the queued StartAdb() request.
  iface_client_ = {};
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->set_hold_disable_endpoint(false);
    env.fake_dev_->ReleaseDisableEndpoints();
  });

  driver_test_.runtime().RunUntil([&]() { return stop_done.load() && start2_done.load(); });
  WaitForState(State::kAwaitingUsbConnection);

  fidl::WireSyncClient<fadb::UsbAdbImpl> usb_impl2(std::move(client_end2));

  // Re-enable USB and verify the new ADB session comes online.
  WaitConfigured();
  EnableUsb();
  EventHandler handler2;
  handler2.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl2, handler2);

  usb_impl2 = {};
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

  auto iface_client_end = iface_client_.TakeClientEnd();
  fidl::WireClient async_iface(std::move(iface_client_end),
                               fdf::Dispatcher::GetCurrent()->async_dispatcher());

  // 1. SetConfigured(false) moves the driver into kStoppingForReconnect.
  std::atomic<bool> unconfigured_done = false;
  async_iface->SetConfigured(false, fuchsia_hardware_usb_descriptor::wire::UsbSpeed::kHigh)
      .ThenExactlyOnce([&](auto& result) {
        auto done = fit::defer([&]() { unconfigured_done = true; });
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          EXPECT_TRUE(result->is_ok());
        }
      });
  WaitForState(State::kStoppingForReconnect);

  // 2. Host sends SetConfigured(true) while still in kStoppingForReconnect, setting
  // PostStopAction::kReconfigure.
  std::atomic<bool> reconfigured_done = false;
  async_iface->SetConfigured(true, fuchsia_hardware_usb_descriptor::wire::UsbSpeed::kHigh)
      .ThenExactlyOnce([&](auto& result) {
        auto done = fit::defer([&]() { reconfigured_done = true; });
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          EXPECT_TRUE(result->is_ok());
        }
      });
  driver_test_.runtime().RunUntil([&]() { return reconfigured_done.load(); });

  // 3. StopAdb() arrives before DisableEndpoint finishes. Because the host believes the interface
  // is configured, StopAdb() promotes the post-stop action to a USB reset and deconfigures USB
  // once DisableEndpoint finishes.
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
  handler.expected_statuses_.emplace(fadb::StatusFlags(0));
  ExpectHandleOneEventSafe(usb_impl, handler);

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->set_hold_disable_endpoint(false);
    env.fake_dev_->ReleaseDisableEndpoints();
  });

  driver_test_.runtime().RunUntil([&]() { return stop_done.load() && unconfigured_done.load(); });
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
  handler.expected_statuses_.emplace(fadb::StatusFlags(0));
  ExpectHandleOneEventSafe(usb_impl, handler);

  driver_test_.runtime().RunUntil([&]() {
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

  driver_test_.runtime().RunUntil([&]() { return stop_done.load(); });
  WaitForState(State::kAwaitingUsbConnection);

  usb_impl = {};
  async_client = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StartAdbDefersEndpointConnectUntilStopCompletes) {
  auto usb_impl1 = NormalStartAdb();
  EventHandler handler1;
  handler1.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl1, handler1);

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->clear_connected_endpoints();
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
  std::atomic<bool> start_done = false;
  async_client->StartAdb(std::move(adb_server2), std::move(out_server2), std::move(in_server2))
      .ThenExactlyOnce([&](auto& result) {
        auto done = fit::defer([&]() { start_done = true; });
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          EXPECT_TRUE(result->is_ok());
        }
      });
  driver_test_.runtime().RunUntilIdle();
  EXPECT_FALSE(stop_done.load());
  EXPECT_FALSE(start_done.load());
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    EXPECT_TRUE(env.fake_dev_->connected_endpoints().empty());
    EXPECT_EQ(env.fake_dev_->deconfigure_count(), 0u);
  });

  iface_client_ = {};
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->set_hold_disable_endpoint(false);
    env.fake_dev_->ReleaseDisableEndpoints();
  });

  driver_test_.runtime().RunUntil([&]() { return stop_done.load() && start_done.load(); });
  WaitForState(State::kAwaitingUsbConnection);
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    EXPECT_EQ(env.fake_dev_->deconfigure_count(), 1u);
    EXPECT_TRUE(env.fake_dev_->is_configured());
    auto connected = env.fake_dev_->connected_endpoints();
    ASSERT_EQ(connected.size(), 2u);
    EXPECT_EQ(connected[0], kBulkOutEp);
    EXPECT_EQ(connected[1], kBulkInEp);
  });

  out_client2.reset();
  in_client2.reset();
  adb_client2.reset();
  async_client = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StopAdbCancelsPendingStartAdbDuringStop) {
  auto usb_impl1 = NormalStartAdb();
  EventHandler handler1;
  handler1.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl1, handler1);

  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->set_hold_disable_endpoint(true); });

  auto dev_client_end = client_.TakeClientEnd();
  fidl::WireClient async_client(std::move(dev_client_end),
                                fdf::Dispatcher::GetCurrent()->async_dispatcher());
  std::atomic<bool> stop1_done = false;
  async_client->StopAdb().ThenExactlyOnce([&](auto& result) {
    auto done = fit::defer([&]() { stop1_done = true; });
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
  driver_test_.runtime().RunUntilIdle();
  EXPECT_FALSE(start2_done.load());

  std::atomic<bool> stop2_done = false;
  async_client->StopAdb().ThenExactlyOnce([&](auto& result) {
    auto done = fit::defer([&]() { stop2_done = true; });
    EXPECT_TRUE(result.ok());
    if (result.ok()) {
      EXPECT_TRUE(result->is_ok());
    }
  });

  driver_test_.runtime().RunUntil([&]() { return start2_done.load(); });
  EXPECT_EQ(start2_status.load(), ZX_ERR_CANCELED);
  EXPECT_FALSE(stop1_done.load());
  EXPECT_FALSE(stop2_done.load());

  iface_client_ = {};
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->set_hold_disable_endpoint(false);
    env.fake_dev_->ReleaseDisableEndpoints();
  });

  driver_test_.runtime().RunUntil([&]() { return stop1_done.load() && stop2_done.load(); });
  WaitForState(State::kAwaitingUsbConnection);

  out_client2.reset();
  in_client2.reset();
  adb_client2.reset();
  async_client = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StartAdbRetiresPeerClosedBindingImmediately) {
  AdbClientEndpoints eps1;
  auto start1 = CallStartAdb(&eps1);
  ASSERT_TRUE(start1.ok());
  ASSERT_TRUE(start1->is_ok());

  // Close the client channel without calling StopAdb() and immediately call StartAdb() with a new
  // channel before any async unbind callback runs.
  eps1.interface.reset();
  eps1.bulk_out.reset();
  eps1.bulk_in.reset();

  AdbClientEndpoints eps2;
  auto start2 = CallStartAdb(&eps2);
  ASSERT_TRUE(start2.ok());
  EXPECT_TRUE(start2->is_ok()) << (start2->is_error() ? zx_status_get_string(start2->error_value())
                                                      : "");

  eps2.interface.reset();
  eps2.bulk_out.reset();
  eps2.bulk_in.reset();
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, DriverStopFailsPendingStartAdbWithBadState) {
  auto usb_impl1 = NormalStartAdb();
  EventHandler handler1;
  handler1.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl1, handler1);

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
  handler1.expected_statuses_.emplace(fadb::StatusFlags(0));
  ExpectHandleOneEventSafe(usb_impl1, handler1);
  usb_impl1 = {};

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

  iface_client_ = {};
  fit::closure release_on_unbind;
  release_on_unbind = [&]() {
    bool unbinding = false;
    driver_test_.RunInDriverContext([&](UsbAdbDevice& dev) {
      unbinding = (UsbAdbTestHelper::state(dev) == State::kStoppingForUnbind);
    });
    if (!unbinding) {
      async::PostTask(fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                      [&]() { release_on_unbind(); });
      return;
    }
    driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
      env.fake_dev_->set_hold_disable_endpoint(false);
      env.fake_dev_->ReleaseDisableEndpoints();
    });
  };
  async::PostTask(fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                  [&]() { release_on_unbind(); });

  ASSERT_TRUE(driver_test_.StopDriver().is_ok());
  driver_stopped_ = true;

  driver_test_.runtime().RunUntil([&]() { return stop_done.load() && start2_done.load(); });
  EXPECT_EQ(start2_status.load(), ZX_ERR_BAD_STATE);

  adb_client2.reset();
  out_client2.reset();
  in_client2.reset();
  async_client = {};
}

TEST_F(UsbAdbTest, PendingStartAdbPeerCloseRejectedOnStopComplete) {
  auto usb_impl1 = NormalStartAdb();
  EventHandler handler1;
  handler1.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl1, handler1);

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
  handler1.expected_statuses_.emplace(fadb::StatusFlags(0));
  ExpectHandleOneEventSafe(usb_impl1, handler1);
  usb_impl1 = {};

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

  adb_client2.reset();

  iface_client_ = {};
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->set_hold_disable_endpoint(false);
    env.fake_dev_->ReleaseDisableEndpoints();
  });

  driver_test_.runtime().RunUntil([&]() { return stop_done.load() && start2_done.load(); });
  EXPECT_EQ(start2_status.load(), ZX_ERR_CANCELED);
  WaitForState(State::kAwaitingUsbConnection);
  driver_test_.RunInDriverContext([](UsbAdbDevice& dev) {
    EXPECT_FALSE(UsbAdbTestHelper::has_adb_binding(dev));
    EXPECT_FALSE(UsbAdbTestHelper::has_pending_start_adb(dev));
  });

  out_client2.reset();
  in_client2.reset();
  async_client = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StartAdbRetiresPeerClosedPendingStartDuringStop) {
  auto usb_impl1 = NormalStartAdb();
  EventHandler handler1;
  handler1.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl1, handler1);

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
  handler1.expected_statuses_.emplace(fadb::StatusFlags(0));
  ExpectHandleOneEventSafe(usb_impl1, handler1);
  usb_impl1 = {};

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

  adb_client2.reset();

  auto [adb_client3, adb_server3] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  auto [out_client3, out_server3] =
      fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto [in_client3, in_server3] =
      fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  std::atomic<zx_status_t> start3_status = ZX_ERR_INTERNAL;
  std::atomic<bool> start3_done = false;
  async_client->StartAdb(std::move(adb_server3), std::move(out_server3), std::move(in_server3))
      .ThenExactlyOnce([&](auto& result) {
        auto done = fit::defer([&]() { start3_done = true; });
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          start3_status = result->is_error() ? result->error_value() : ZX_OK;
        }
      });

  driver_test_.runtime().RunUntil([&]() { return start2_done.load(); });
  EXPECT_EQ(start2_status.load(), ZX_ERR_CANCELED);
  WaitForPendingStartAdb();
  EXPECT_FALSE(start3_done.load());

  iface_client_ = {};
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->set_hold_disable_endpoint(false);
    env.fake_dev_->ReleaseDisableEndpoints();
  });

  driver_test_.runtime().RunUntil([&]() { return stop_done.load() && start3_done.load(); });
  EXPECT_EQ(start3_status.load(), ZX_OK);
  WaitForState(State::kAwaitingUsbConnection);
  driver_test_.RunInDriverContext([](UsbAdbDevice& dev) {
    EXPECT_TRUE(UsbAdbTestHelper::has_adb_binding(dev));
    EXPECT_FALSE(UsbAdbTestHelper::has_pending_start_adb(dev));
  });

  out_client2.reset();
  in_client2.reset();
  adb_client3.reset();
  out_client3.reset();
  in_client3.reset();
  async_client = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, ConcurrentStartAdbDuringStopReturnsAlreadyBound) {
  auto usb_impl1 = NormalStartAdb();
  EventHandler handler1;
  handler1.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl1, handler1);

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
  handler1.expected_statuses_.emplace(fadb::StatusFlags(0));
  ExpectHandleOneEventSafe(usb_impl1, handler1);
  usb_impl1 = {};

  auto [adb_client2, adb_server2] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  auto [out_client2, out_server2] =
      fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto [in_client2, in_server2] =
      fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  std::atomic<zx_status_t> start2_status = ZX_ERR_INTERNAL;
  std::atomic<bool> start2_done = false;
  async_client->StartAdb(std::move(adb_server2), std::move(out_server2), std::move(in_server2))
      .ThenExactlyOnce([&](auto& result) {
        auto done = fit::defer([&]() { start2_done = true; });
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          start2_status = result->is_error() ? result->error_value() : ZX_OK;
        }
      });
  WaitForPendingStartAdb();
  EXPECT_FALSE(start2_done.load());

  auto [adb_client3, adb_server3] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  auto [out_client3, out_server3] =
      fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto [in_client3, in_server3] =
      fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  std::atomic<zx_status_t> start3_status = ZX_OK;
  std::atomic<bool> start3_done = false;
  async_client->StartAdb(std::move(adb_server3), std::move(out_server3), std::move(in_server3))
      .ThenExactlyOnce([&](auto& result) {
        auto done = fit::defer([&]() { start3_done = true; });
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          EXPECT_TRUE(result->is_error());
          if (result->is_error()) {
            start3_status = result->error_value();
          }
        }
      });
  driver_test_.runtime().RunUntil([&]() { return start3_done.load(); });
  EXPECT_EQ(start3_status.load(), ZX_ERR_ALREADY_BOUND);
  EXPECT_FALSE(start2_done.load());

  iface_client_ = {};
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->set_hold_disable_endpoint(false);
    env.fake_dev_->ReleaseDisableEndpoints();
  });

  driver_test_.runtime().RunUntil([&]() { return stop_done.load() && start2_done.load(); });
  EXPECT_EQ(start2_status.load(), ZX_OK);
  WaitForState(State::kAwaitingUsbConnection);
  driver_test_.RunInDriverContext(
      [](UsbAdbDevice& dev) { EXPECT_TRUE(UsbAdbTestHelper::has_adb_binding(dev)); });

  adb_client2.reset();
  out_client2.reset();
  in_client2.reset();
  adb_client3.reset();
  out_client3.reset();
  in_client3.reset();
  async_client = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StartAdbRetiresPeerClosedBindingWhileOnline) {
  auto usb_impl1 = NormalStartAdb();
  EventHandler handler1;
  handler1.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl1, handler1);

  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->set_hold_disable_endpoint(true); });

  auto dev_client_end = client_.TakeClientEnd();
  fidl::WireClient async_client(std::move(dev_client_end),
                                fdf::Dispatcher::GetCurrent()->async_dispatcher());

  // Pause the driver dispatcher so StartAdb() is queued ahead of adb_binding_'s async unbind
  // callback while usb_impl1 is already peer-closed and State::kOnline is still active.
  auto [adb_client2, adb_server2] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  auto [out_client2, out_server2] =
      fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto [in_client2, in_server2] =
      fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  std::atomic<zx_status_t> start2_status = ZX_ERR_INTERNAL;
  std::atomic<bool> start2_done = false;
  {
    libsync::Completion gate_entered;
    libsync::Completion gate_release;
    libsync::Completion gate_exited;
    driver_test_.RunInDriverContext([&](UsbAdbDevice& dev) {
      ASSERT_EQ(async::PostTask(UsbAdbTestHelper::dispatcher(dev),
                                [&]() {
                                  gate_entered.Signal();
                                  gate_release.Wait();
                                  gate_exited.Signal();
                                }),
                ZX_OK);
    });
    auto unblock = fit::defer([&]() {
      gate_release.Signal();
      gate_exited.Wait();
    });
    gate_entered.Wait();

    async_client->StartAdb(std::move(adb_server2), std::move(out_server2), std::move(in_server2))
        .ThenExactlyOnce([&](auto& result) {
          auto done = fit::defer([&]() { start2_done = true; });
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
    env.fake_dev_->set_hold_disable_endpoint(false);
    env.fake_dev_->ReleaseDisableEndpoints();
  });

  driver_test_.runtime().RunUntil([&]() { return start2_done.load(); });
  EXPECT_EQ(start2_status.load(), ZX_OK);
  WaitForState(State::kAwaitingUsbConnection);
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_EQ(env.fake_dev_->deconfigure_count(), 1u); });
  driver_test_.RunInDriverContext([](UsbAdbDevice& dev) {
    EXPECT_TRUE(UsbAdbTestHelper::has_adb_binding(dev));
    EXPECT_FALSE(UsbAdbTestHelper::has_pending_start_adb(dev));
  });

  adb_client2.reset();
  out_client2.reset();
  in_client2.reset();
  async_client = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StartAdbWithPeerClosedChannelWhileOnlineReturnsCanceled) {
  WaitConfigured();
  EnableUsb();
  WaitForState(State::kOnline);

  auto [adb_client, adb_server] = fidl::Endpoints<fadb::UsbAdbImpl>::Create();
  auto [out_client, out_server] =
      fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  auto [in_client, in_server] = fidl::Endpoints<fuchsia_hardware_usb_endpoint::Endpoint>::Create();
  adb_client.reset();

  auto start =
      client_->StartAdb(std::move(adb_server), std::move(out_server), std::move(in_server));
  ASSERT_TRUE(start.ok());
  ASSERT_TRUE(start->is_error());
  EXPECT_EQ(start->error_value(), ZX_ERR_CANCELED);

  driver_test_.RunInDriverContext([](UsbAdbDevice& dev) {
    EXPECT_EQ(UsbAdbTestHelper::state(dev), State::kOnline);
    EXPECT_FALSE(UsbAdbTestHelper::has_adb_binding(dev));
  });
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    EXPECT_EQ(env.fake_dev_->deconfigure_count(), 0u);
    EXPECT_TRUE(env.fake_dev_->connected_endpoints().empty());
  });

  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StopCompleteWaitsForAsyncDisableEndpoint) {
  auto usb_impl = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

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
  handler.expected_statuses_.emplace(fadb::StatusFlags(0));
  ExpectHandleOneEventSafe(usb_impl, handler);

  driver_test_.runtime().RunUntil([&]() {
    size_t disabled_count = 0;
    driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
      disabled_count = env.fake_dev_->disabled_endpoints().size();
    });
    return disabled_count == 2u;
  });
  driver_test_.RunInDriverContext([](UsbAdbDevice& dev) {
    EXPECT_FALSE(UsbAdbTestHelper::DisableEndpointsCompleted(dev));
    EXPECT_EQ(UsbAdbTestHelper::state(dev), State::kStoppingForReconnect);
  });
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    EXPECT_EQ(env.fake_dev_->deconfigure_count(), 0u);
    EXPECT_TRUE(env.fake_dev_->disconnected_endpoints().empty());
  });
  EXPECT_FALSE(stop_done.load());

  iface_client_ = {};
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->set_hold_disable_endpoint(false);
    env.fake_dev_->ReleaseDisableEndpoints();
  });

  driver_test_.runtime().RunUntil([&]() { return stop_done.load(); });
  WaitForState(State::kAwaitingUsbConnection);
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    EXPECT_EQ(env.fake_dev_->deconfigure_count(), 1u);
    std::vector<uint8_t> expected = {kBulkOutEp, kBulkInEp};
    EXPECT_EQ(env.fake_dev_->disconnected_endpoints(), expected);
  });

  usb_impl = {};
  async_client = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StartAdbEndpointsDisconnectOnStopAdbOffline) {
  AdbClientEndpoints eps;
  auto start_res = CallStartAdb(&eps);
  ASSERT_TRUE(start_res.ok());
  ASSERT_TRUE(start_res->is_ok());

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->clear_disconnected_endpoints();
    env.fake_dev_->clear_disabled_endpoints();
  });

  auto stop_res = client_->StopAdb();
  ASSERT_TRUE(stop_res.ok());
  ASSERT_TRUE(stop_res->is_ok());

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    EXPECT_TRUE(env.fake_dev_->disabled_endpoints().empty());
    std::vector<uint8_t> expected = {kBulkOutEp, kBulkInEp};
    EXPECT_EQ(env.fake_dev_->disconnected_endpoints(), expected);
    EXPECT_EQ(env.fake_dev_->bound_endpoint_count(), 0u);
  });
  WaitEndpointsClosed(eps.bulk_out.channel(), eps.bulk_in.channel());

  // A subsequent session binds cleanly after offline teardown.
  AdbClientEndpoints eps2;
  auto start2_res = CallStartAdb(&eps2);
  ASSERT_TRUE(start2_res.ok());
  EXPECT_TRUE(start2_res->is_ok());

  eps2.interface.reset();
  eps2.bulk_out.reset();
  eps2.bulk_in.reset();
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StartAdbEndpointsDisconnectOnUnbindOfflineAndOnline) {
  // Offline client unbind disconnects caller-owned endpoints synchronously.
  {
    AdbClientEndpoints eps;
    auto start_res = CallStartAdb(&eps);
    ASSERT_TRUE(start_res.ok());
    ASSERT_TRUE(start_res->is_ok());

    driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
      env.fake_dev_->clear_disconnected_endpoints();
      env.fake_dev_->clear_disabled_endpoints();
    });

    eps.interface.reset();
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
      EXPECT_EQ(env.fake_dev_->bound_endpoint_count(), 0u);
    });
    WaitEndpointsClosed(eps.bulk_out.channel(), eps.bulk_in.channel());
  }

  // Online client unbind disconnects caller-owned endpoints after DisableEndpoint completes.
  {
    AdbClientEndpoints eps;
    auto start_res = CallStartAdb(&eps);
    ASSERT_TRUE(start_res.ok());
    ASSERT_TRUE(start_res->is_ok());

    WaitConfigured();
    EnableUsb();

    driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
      env.fake_dev_->clear_disconnected_endpoints();
      env.fake_dev_->clear_disabled_endpoints();
    });

    iface_client_ = {};
    eps.interface.reset();
    WaitForState(State::kAwaitingUsbConnection);

    driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
      std::vector<uint8_t> expected = {kBulkOutEp, kBulkInEp};
      EXPECT_EQ(env.fake_dev_->disabled_endpoints(), expected);
      EXPECT_EQ(env.fake_dev_->disconnected_endpoints(), expected);
      EXPECT_EQ(env.fake_dev_->bound_endpoint_count(), 0u);
    });
    WaitEndpointsClosed(eps.bulk_out.channel(), eps.bulk_in.channel());
  }

  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StartAdbEndpointsDisconnectOnDriverStop) {
  AdbClientEndpoints eps;
  auto start_res = CallStartAdb(&eps);
  ASSERT_TRUE(start_res.ok());
  ASSERT_TRUE(start_res->is_ok());

  WaitConfigured();
  EnableUsb();

  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->clear_disconnected_endpoints(); });

  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    std::vector<uint8_t> expected = {kBulkOutEp, kBulkInEp};
    EXPECT_EQ(env.fake_dev_->disconnected_endpoints(), expected);
    EXPECT_EQ(env.fake_dev_->bound_endpoint_count(), 0u);
  });
  WaitEndpointsClosed(eps.bulk_out.channel(), eps.bulk_in.channel());
}

TEST_F(UsbAdbTest, StartAdbEndpointsDisconnectOnOfflineDriverStop) {
  AdbClientEndpoints eps;
  auto start_res = CallStartAdb(&eps);
  ASSERT_TRUE(start_res.ok());
  ASSERT_TRUE(start_res->is_ok());

  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->clear_disconnected_endpoints(); });

  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    std::vector<uint8_t> expected = {kBulkOutEp, kBulkInEp};
    EXPECT_EQ(env.fake_dev_->disconnected_endpoints(), expected);
    EXPECT_EQ(env.fake_dev_->bound_endpoint_count(), 0u);
  });
  WaitEndpointsClosed(eps.bulk_out.channel(), eps.bulk_in.channel());
}

TEST_F(UsbAdbTest, SetConfiguredFalseWithActiveEndpointsDoesNotDisconnect) {
  AdbClientEndpoints eps;
  auto start_res = CallStartAdb(&eps);
  ASSERT_TRUE(start_res.ok());
  ASSERT_TRUE(start_res->is_ok());

  WaitConfigured();
  EnableUsb();

  fidl::WireSyncClient<fadb::UsbAdbImpl> usb_impl(std::move(eps.interface));
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->clear_disconnected_endpoints(); });

  ASSERT_TRUE(iface_client_
                  ->SetConfigured({{
                      .configured = false,
                      .speed = fdescriptor::UsbSpeed::kHigh,
                  }})
                  .is_ok());
  WaitForState(State::kAwaitingUsbConnection);
  handler.expected_statuses_.emplace(fadb::StatusFlags(0));
  ExpectHandleOneEventSafe(usb_impl, handler);

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    EXPECT_TRUE(env.fake_dev_->disconnected_endpoints().empty());
    EXPECT_EQ(env.fake_dev_->bound_endpoint_count(), 2u);
  });

  // Endpoints remain bound and usable across SetConfigured(false) -> SetConfigured(true).
  fidl::WireSyncClient<fuchsia_hardware_usb_endpoint::Endpoint> out_ep(std::move(eps.bulk_out));
  fidl::WireSyncClient<fuchsia_hardware_usb_endpoint::Endpoint> in_ep(std::move(eps.bulk_in));
  EXPECT_TRUE(out_ep->CancelAll().ok());
  EXPECT_TRUE(in_ep->CancelAll().ok());

  EnableUsb();
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);
  EXPECT_TRUE(out_ep->CancelAll().ok());
  EXPECT_TRUE(in_ep->CancelAll().ok());

  iface_client_ = {};
  auto stop_res = client_->StopAdb();
  ASSERT_TRUE(stop_res.ok());
  EXPECT_TRUE(stop_res->is_ok());
  WaitForState(State::kAwaitingUsbConnection);

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    std::vector<uint8_t> expected = {kBulkOutEp, kBulkInEp};
    EXPECT_EQ(env.fake_dev_->disconnected_endpoints(), expected);
    EXPECT_EQ(env.fake_dev_->bound_endpoint_count(), 0u);
  });

  usb_impl = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StartAdbDuringPendingReconfigureConnectsBeforeEnable) {
  EnableUsb();

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->clear_endpoint_ops();
    env.fake_dev_->clear_endpoints_bound_at_configure();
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

  // Queue StartAdb while stopping with kReconfigure pending.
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

  // Endpoints were connected prior to EnableEndpoints() and the client received kOnline.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    std::vector<std::pair<uint8_t, bool>> expected = {
        {kBulkOutEp, true},
        {kBulkInEp, true},
    };
    EXPECT_EQ(env.fake_dev_->endpoints_bound_at_configure(), expected);
  });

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

TEST_F(UsbAdbTest, StopAdbDuringSetConfiguredFalseDisconnectsEndpointsAfterDisable) {
  AdbClientEndpoints eps;
  auto start_res = CallStartAdb(&eps);
  ASSERT_TRUE(start_res.ok());
  ASSERT_TRUE(start_res->is_ok());
  WaitConfigured();
  EnableUsb();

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
  WaitEndpointsClosed(eps.bulk_out.channel(), eps.bulk_in.channel());

  eps = {};
  async_client = {};
  async_iface = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StopDriverDuringSetConfiguredFalseFailsQueuedStartAdb) {
  AdbClientEndpoints eps;
  auto start_res = CallStartAdb(&eps);
  ASSERT_TRUE(start_res.ok());
  ASSERT_TRUE(start_res->is_ok());
  WaitConfigured();
  EnableUsb();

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
  // DisableEndpoint calls so CheckUsbStopComplete() disconnects the active endpoints and fails the
  // queued StartAdb with ZX_ERR_BAD_STATE.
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
  WaitEndpointsClosed(eps.bulk_out.channel(), eps.bulk_in.channel());
  WaitEndpointsClosed(out_client2.channel(), in_client2.channel());
  zx_signals_t observed = 0;
  EXPECT_EQ(adb_client2.channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(), &observed),
            ZX_OK);

  eps = {};
  adb_client2.reset();
  out_client2.reset();
  in_client2.reset();
  async_client = {};
  async_iface = {};
}

TEST_F(UsbAdbTest, SetConfiguredFalseDisconnectsEndpointsWhenClientPeerCloses) {
  AdbClientEndpoints eps;
  auto start_res = CallStartAdb(&eps);
  ASSERT_TRUE(start_res.ok());
  ASSERT_TRUE(start_res->is_ok());
  WaitConfigured();
  EnableUsb();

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
    eps.interface.reset();
  }

  driver_test_.runtime().RunUntil([&]() { return unconfigure_done.load(); });
  WaitForState(State::kAwaitingUsbConnection);
  std::vector<uint8_t> expected = {kBulkOutEp, kBulkInEp};
  EXPECT_EQ(disconnected_on_unconfigure, expected);
  driver_test_.RunInEnvironmentTypeContext([&](UsbAdbEnvironment& env) {
    EXPECT_EQ(env.fake_dev_->disconnected_endpoints(), expected);
  });
  WaitEndpointsClosed(eps.bulk_out.channel(), eps.bulk_in.channel());

  eps = {};
  async_iface = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StartAdbRetriesAfterDisconnectAndRollbackFailures) {
  AdbClientEndpoints eps1;
  auto start_res1 = CallStartAdb(&eps1);
  ASSERT_TRUE(start_res1.ok());
  ASSERT_TRUE(start_res1->is_ok());

  // Fail bulk IN disconnect during StopAdb() so bulk IN remains bound in the function driver.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->clear_endpoint_ops();
    env.fake_dev_->set_fail_disconnect_endpoint_addr(kBulkInEp, ZX_ERR_IO);
  });
  auto stop_res = client_->StopAdb();
  ASSERT_TRUE(stop_res.ok());
  EXPECT_TRUE(stop_res->is_ok());

  // Retrying StartAdb() disconnects only the still-connected bulk IN before connecting both.
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->clear_endpoint_ops();
    env.fake_dev_->set_fail_disconnect_endpoint_addr(std::nullopt);
  });
  AdbClientEndpoints eps2;
  auto start_res2 = CallStartAdb(&eps2);
  ASSERT_TRUE(start_res2.ok());
  ASSERT_TRUE(start_res2->is_ok());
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
    env.fake_dev_->set_fail_connect_to_endpoint_addr(kBulkInEp);
    env.fake_dev_->set_fail_disconnect_endpoint_addr(kBulkOutEp, ZX_ERR_IO);
  });
  {
    AdbClientEndpoints eps_fail;
    auto res = CallStartAdb(&eps_fail);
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
  AdbClientEndpoints eps3;
  auto start_res3 = CallStartAdb(&eps3);
  ASSERT_TRUE(start_res3.ok());
  ASSERT_TRUE(start_res3->is_ok());
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    std::vector<AdbFakeUsb::EndpointOp> expected = {
        {AdbFakeUsb::EndpointOpKind::kDisconnect, kBulkOutEp},
        {AdbFakeUsb::EndpointOpKind::kConnect, kBulkOutEp},
        {AdbFakeUsb::EndpointOpKind::kConnect, kBulkInEp},
    };
    EXPECT_EQ(env.fake_dev_->endpoint_ops(), expected);
  });

  eps1 = {};
  eps2 = {};
  eps3 = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StartAdbRejectsPeerClosedEndpoints) {
  WaitConfigured();
  EnableUsb();

  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->clear_endpoint_ops(); });

  // Peer-closed bulk_out while online fails with ZX_ERR_CANCELED without touching endpoints.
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

  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StartUsbFailureFailsPendingStartAdb) {
  auto usb_impl1 = NormalStartAdb();
  EventHandler handler1;
  handler1.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl1, handler1);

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
  handler1.expected_statuses_.emplace(fadb::StatusFlags(0));
  ExpectHandleOneEventSafe(usb_impl1, handler1);
  usb_impl1 = {};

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

  iface_client_ = {};
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->set_configure_status(ZX_ERR_BAD_STATE);
    env.fake_dev_->set_hold_disable_endpoint(false);
    env.fake_dev_->ReleaseDisableEndpoints();
  });

  driver_test_.runtime().RunUntil([&]() { return stop_done.load() && start2_done.load(); });
  EXPECT_EQ(start2_status.load(), ZX_ERR_BAD_STATE);
  WaitForState(State::kAwaitingUsbConnection);
  driver_test_.RunInDriverContext([](UsbAdbDevice& dev) {
    EXPECT_FALSE(UsbAdbTestHelper::has_usb_function_binding(dev));
    EXPECT_FALSE(UsbAdbTestHelper::has_adb_binding(dev));
    EXPECT_FALSE(UsbAdbTestHelper::has_pending_start_adb(dev));
  });
  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { EXPECT_EQ(env.fake_dev_->bound_endpoint_count(), 0u); });
  WaitEndpointsClosed(out_client2.channel(), in_client2.channel());
  zx_signals_t observed = 0;
  EXPECT_EQ(adb_client2.channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::time::infinite(), &observed),
            ZX_OK);

  adb_client2.reset();
  out_client2.reset();
  in_client2.reset();
  async_client = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, SetConfiguredFalseSendsOfflineBeforeDisableEndpointCompletes) {
  auto usb_impl = NormalStartAdb();
  EventHandler handler;
  handler.expected_statuses_.emplace(fadb::StatusFlags::kOnline);
  ExpectHandleOneEventSafe(usb_impl, handler);

  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->set_hold_disable_endpoint(true); });

  auto iface_client_end = iface_client_.TakeClientEnd();
  fidl::WireClient async_iface(std::move(iface_client_end),
                               fdf::Dispatcher::GetCurrent()->async_dispatcher());
  std::atomic<bool> unconfigure_done = false;
  async_iface->SetConfigured(false, fuchsia_hardware_usb_descriptor::wire::UsbSpeed::kHigh)
      .ThenExactlyOnce([&](auto& result) {
        auto done = fit::defer([&]() { unconfigure_done = true; });
        EXPECT_TRUE(result.ok());
        if (result.ok()) {
          EXPECT_TRUE(result->is_ok());
        }
      });

  WaitForState(State::kStoppingForReconnect);
  EXPECT_FALSE(unconfigure_done.load());

  // OnStatusChanged(0) must arrive immediately while DisableEndpoint is still held.
  handler.expected_statuses_.emplace(fadb::StatusFlags(0));
  ExpectHandleOneEventSafe(usb_impl, handler);
  EXPECT_FALSE(unconfigure_done.load());

  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    env.fake_dev_->set_hold_disable_endpoint(false);
    env.fake_dev_->ReleaseDisableEndpoints();
  });
  driver_test_.runtime().RunUntil([&]() { return unconfigure_done.load(); });
  WaitForState(State::kAwaitingUsbConnection);

  // CheckUsbStopComplete must not send a duplicate OnStatusChanged(0).
  EXPECT_EQ(usb_impl.client_end().channel().wait_one(ZX_CHANNEL_READABLE, zx::time::infinite_past(),
                                                     nullptr),
            ZX_ERR_TIMED_OUT);

  usb_impl = {};
  async_iface = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, StopAdbRetiresPeerClosedBindingCleanly) {
  AdbClientEndpoints eps;
  auto start_res = CallStartAdb(&eps);
  ASSERT_TRUE(start_res.ok());
  ASSERT_TRUE(start_res->is_ok());
  WaitConfigured();
  EnableUsb();

  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->clear_disconnected_endpoints(); });

  auto dev_client_end = client_.TakeClientEnd();
  fidl::WireClient async_client(std::move(dev_client_end),
                                fdf::Dispatcher::GetCurrent()->async_dispatcher());
  std::atomic<bool> stop_done = false;
  {
    libsync::Completion gate_entered;
    libsync::Completion gate_release;
    libsync::Completion gate_exited;
    driver_test_.RunInDriverContext([&](UsbAdbDevice& dev) {
      ASSERT_EQ(async::PostTask(UsbAdbTestHelper::dispatcher(dev),
                                [&]() {
                                  gate_entered.Signal();
                                  gate_release.Wait();
                                  gate_exited.Signal();
                                }),
                ZX_OK);
    });
    auto unblock = fit::defer([&]() {
      gate_release.Signal();
      gate_exited.Wait();
    });
    gate_entered.Wait();

    // Queue StopAdb() ahead of adb_binding_'s async unbind handler while UsbAdbImpl is already
    // peer-closed.
    async_client->StopAdb().ThenExactlyOnce([&](auto& result) {
      auto done = fit::defer([&]() { stop_done = true; });
      EXPECT_TRUE(result.ok());
      if (result.ok()) {
        EXPECT_TRUE(result->is_ok());
      }
    });
    eps.interface.reset();
  }

  driver_test_.runtime().RunUntil([&]() { return stop_done.load(); });
  WaitForState(State::kAwaitingUsbConnection);
  EXPECT_TRUE(HasFunctionEvent("adb_client_disconnected: unbind"));
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    std::vector<uint8_t> expected = {kBulkOutEp, kBulkInEp};
    EXPECT_EQ(env.fake_dev_->disconnected_endpoints(), expected);
    EXPECT_EQ(env.fake_dev_->bound_endpoint_count(), 0u);
  });
  WaitEndpointsClosed(eps.bulk_out.channel(), eps.bulk_in.channel());

  eps = {};
  async_client = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

TEST_F(UsbAdbTest, SetConfiguredFalseRetiresPeerClosedBindingBeforeDisableEndpoint) {
  AdbClientEndpoints eps;
  auto start_res = CallStartAdb(&eps);
  ASSERT_TRUE(start_res.ok());
  ASSERT_TRUE(start_res->is_ok());
  WaitConfigured();
  EnableUsb();

  driver_test_.RunInEnvironmentTypeContext(
      [](UsbAdbEnvironment& env) { env.fake_dev_->clear_disconnected_endpoints(); });

  auto iface_client_end = iface_client_.TakeClientEnd();
  fidl::Client async_iface(std::move(iface_client_end),
                           fdf::Dispatcher::GetCurrent()->async_dispatcher());
  std::atomic<bool> unconfigure_done = false;
  std::vector<uint8_t> disconnected_on_unconfigure;
  {
    libsync::Completion gate_entered;
    libsync::Completion gate_release;
    libsync::Completion gate_exited;
    driver_test_.RunInDriverContext([&](UsbAdbDevice& dev) {
      ASSERT_EQ(async::PostTask(UsbAdbTestHelper::dispatcher(dev),
                                [&]() {
                                  gate_entered.Signal();
                                  gate_release.Wait();
                                  gate_exited.Signal();
                                }),
                ZX_OK);
    });
    auto unblock = fit::defer([&]() {
      gate_release.Signal();
      gate_exited.Wait();
    });
    gate_entered.Wait();

    // Queue SetConfigured(false) ahead of adb_binding_'s async unbind handler while UsbAdbImpl is
    // already peer-closed so ResetOrStopUsb retires the binding before DisableEndpoint.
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
    eps.interface.reset();
  }

  driver_test_.runtime().RunUntil([&]() { return unconfigure_done.load(); });
  WaitForState(State::kAwaitingUsbConnection);
  EXPECT_TRUE(HasFunctionEvent("adb_client_disconnected: unbind"));
  std::vector<uint8_t> expected = {kBulkOutEp, kBulkInEp};
  EXPECT_EQ(disconnected_on_unconfigure, expected);
  driver_test_.RunInEnvironmentTypeContext([](UsbAdbEnvironment& env) {
    EXPECT_EQ(env.fake_dev_->deconfigure_count(), 0u);
    EXPECT_EQ(env.fake_dev_->bound_endpoint_count(), 0u);
  });
  WaitEndpointsClosed(eps.bulk_out.channel(), eps.bulk_in.channel());

  eps = {};
  async_iface = {};
  ASSERT_NO_FATAL_FAILURE(SafeStopDriver());
}

}  // namespace usb_adb_function
