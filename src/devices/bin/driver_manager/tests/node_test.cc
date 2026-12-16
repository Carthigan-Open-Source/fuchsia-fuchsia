// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/bin/driver_manager/node.h"

#include <fidl/fuchsia.component/cpp/wire_test_base.h>
#include <fidl/fuchsia.driver.framework/cpp/common_types_format.h>
#include <fidl/fuchsia.driver.host/cpp/test_base.h>
#include <fidl/fuchsia.power.broker/cpp/wire_test_base.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async/default.h>
#include <lib/async_patterns/testing/cpp/dispatcher_bound.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/driver/component/cpp/node_add_args.h>
#include <lib/sync/cpp/completion.h>

#include <algorithm>
#include <cctype>

#include "src/devices/bin/driver_manager/bind/bind_manager.h"
#include "src/devices/bin/driver_manager/bootup_tracker.h"
#include "src/devices/bin/driver_manager/driver_host.h"
#include "src/devices/bin/driver_manager/resource.h"
#include "src/devices/bin/driver_manager/tests/driver_manager_test_base.h"
#include "src/devices/bin/driver_manager/tests/driver_runner_test_fixture.h"

namespace fdf {
using namespace fuchsia_driver_framework;
}  // namespace fdf

class FakeNodeManager;
class TestController final : public fidl::testing::WireTestBase<fuchsia_component::Controller> {
 public:
  explicit TestController(FakeNodeManager* parent, std::string_view name,
                          fidl::ServerEnd<fuchsia_component::Controller> controller,
                          async_dispatcher_t* dispatcher)
      : parent_(parent),
        name_(name),
        dispatcher_(dispatcher),
        binding_(dispatcher_, std::move(controller), this, fidl::kIgnoreBindingClosure) {}

  void Destroy(DestroyCompleter::Sync& completer) override;

  void Start(StartRequestView request, StartCompleter::Sync& completer) override;

  void handle_unknown_method(fidl::UnknownMethodMetadata<fuchsia_component::Controller> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer) override {}

  void NotImplemented_(const std::string& name, ::fidl::CompleterBase& completer) override {
    printf("Not implemented: TestController::%s\n", name.c_str());
  }

 private:
  FakeNodeManager* parent_;
  std::string name_;
  async_dispatcher_t* dispatcher_;
  fidl::ServerBinding<fuchsia_component::Controller> binding_;
};

class TestRealm final : public fidl::testing::WireTestBase<fuchsia_component::Realm> {
 public:
  explicit TestRealm(async_dispatcher_t* dispatcher) : dispatcher_(dispatcher) {}

  fidl::ClientEnd<fuchsia_component::Realm> Connect() {
    auto [client_end, server_end] = fidl::Endpoints<fuchsia_component::Realm>::Create();
    fidl::BindServer(dispatcher_, std::move(server_end), this);
    return std::move(client_end);
  }

  void CreateChild(CreateChildRequestView request, CreateChildCompleter::Sync& completer) override {
  }

  void DestroyChild(DestroyChildRequestView request,
                    DestroyChildCompleter::Sync& completer) override {
    completer.ReplySuccess();
  }

 private:
  void NotImplemented_(const std::string& name, ::fidl::CompleterBase& completer) override {
    ZX_PANIC("Unimplemented %s", name.c_str());
  }

  async_dispatcher_t* dispatcher_;
  std::unordered_map<std::string, TestController> controllers_;
};

class FakeDriverHost : public driver_manager::DriverHost {
 public:
  using StartCallback = fit::callback<void(zx::result<>)>;
  void Start(fidl::ClientEnd<fuchsia_driver_framework::Node> client_end, std::string node_name,
             fuchsia_driver_framework::wire::NodePropertyDictionary2 node_properties,
             fidl::VectorView<fuchsia_driver_framework::wire::NodeSymbol> symbols,
             fidl::VectorView<fuchsia_driver_framework::wire::Offer> offers,
             fuchsia_component_runner::wire::ComponentStartInfo start_info, zx::event node_token,
             fidl::ServerEnd<fuchsia_driver_host::Driver> driver,
             driver_manager::PowerElementStartArgs power_element_args, StartCallback cb) override {
    start_calls_++;
    drivers_[node_name] = std::move(driver);
    clients_[node_name] = std::move(client_end);
    if (defer_start_) {
      pending_start_callbacks_.emplace_back(node_name, std::move(cb));
      return;
    }
    cb(zx::ok());
  }

  int start_calls() const { return start_calls_; }
  void set_defer_start(bool defer) { defer_start_ = defer; }

  void CompletePendingStart(const std::string& node_name, zx::result<> result) {
    auto it = std::find_if(pending_start_callbacks_.begin(), pending_start_callbacks_.end(),
                           [&](const auto& entry) { return entry.first == node_name; });
    ASSERT_NE(it, pending_start_callbacks_.end());
    auto cb = std::move(it->second);
    pending_start_callbacks_.erase(it);
    cb(result);
  }

  void CompletePendingStarts(zx::result<> result = zx::ok()) {
    auto callbacks = std::move(pending_start_callbacks_);
    pending_start_callbacks_.clear();
    for (auto& [_, cb] : callbacks) {
      cb(result);
    }
  }
  zx::result<uint64_t> GetMainThreadKoid() const override {
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  zx::result<uint64_t> GetProcessKoid() const override { return zx::error(ZX_ERR_NOT_SUPPORTED); }

  void GetProcessKoidAsync(fit::callback<void(zx::result<uint64_t>)> cb) const override {
    if (defer_process_koid_async_) {
      pending_process_koid_callbacks_.push_back(std::move(cb));
      return;
    }
    cb(zx::error(ZX_ERR_NOT_SUPPORTED));
  }

  void set_defer_process_koid_async(bool defer) { defer_process_koid_async_ = defer; }

  size_t pending_process_koid_callbacks_count() const {
    return pending_process_koid_callbacks_.size();
  }

  void CompletePendingProcessKoid(zx::result<uint64_t> result) {
    auto callbacks = std::move(pending_process_koid_callbacks_);
    pending_process_koid_callbacks_.clear();
    for (auto& cb : callbacks) {
      cb(result);
    }
  }

  void CloseDriver(std::string node_name, zx_status_t status = ZX_OK) {
    drivers_[node_name].Close(status);
    clients_[node_name].reset();
  }

  std::tuple<fidl::ServerEnd<fuchsia_driver_host::Driver>,
             fidl::ClientEnd<fuchsia_driver_framework::Node>>
  TakeDriver(const std::string& node_name) {
    auto driver = std::move(drivers_[node_name]);
    auto client = std::move(clients_[node_name]);
    drivers_.erase(node_name);
    clients_.erase(node_name);
    return std::make_tuple(std::move(driver), std::move(client));
  }

 private:
  int start_calls_ = 0;
  bool defer_start_ = false;
  std::vector<std::pair<std::string, StartCallback>> pending_start_callbacks_;
  bool defer_process_koid_async_ = false;
  mutable std::vector<fit::callback<void(zx::result<uint64_t>)>> pending_process_koid_callbacks_;
  std::unordered_map<std::string, fidl::ServerEnd<fuchsia_driver_host::Driver>> drivers_;
  std::unordered_map<std::string, fidl::ClientEnd<fuchsia_driver_framework::Node>> clients_;
};

class StopListener final
    : public fidl::WireAsyncEventHandler<fuchsia_component_runner::ComponentController> {
 public:
  explicit StopListener(async_dispatcher_t* dispatcher,
                        fidl::ClientEnd<fuchsia_component_runner::ComponentController> client)
      : client_(std::move(client), dispatcher, this) {}

  bool is_stopped() const { return stopped_; }

  fidl::WireClient<fuchsia_component_runner::ComponentController>& client() { return client_; }

  void on_fidl_error(::fidl::UnbindInfo error) override { stopped_ = true; }

  void OnStop(
      fidl::WireEvent<fuchsia_component_runner::ComponentController::OnStop>* event) override {
    stopped_ = true;
    auto _ = client_.UnbindMaybeGetEndpoint();
  }
  void handle_unknown_event(
      fidl::UnknownEventMetadata<fuchsia_component_runner::ComponentController> metadata) override {
  }

 private:
  bool stopped_ = false;
  fidl::WireClient<fuchsia_component_runner::ComponentController> client_;
};

class FakeDictionaryUtil : public driver_manager::DictionaryUtil {
 public:
  FakeDictionaryUtil(async_dispatcher_t* dispatcher)
      : driver_manager::DictionaryUtil(
            fidl::Endpoints<fuchsia_component_runtime::Capabilities>::Create().client, dispatcher) {
  }

  void DictionaryDirConnectorOpen(
      const zx::eventpair& dictionary, std::string_view key,
      fit::callback<void(zx::result<fidl::ClientEnd<fuchsia_io::Directory>>)> callback) override {
    if (dir_connector_open_status_ != ZX_OK) {
      callback(zx::error(dir_connector_open_status_));
      return;
    }
    auto [client, server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
    callback(zx::ok(std::move(client)));
  }

  void CreateDictionaryWith(
      std::unordered_map<std::string, fidl::ClientEnd<fuchsia_component_runtime::DirReceiver>>
          receivers,
      fit::callback<void(zx::result<zx::eventpair>)> callback) override {
    receivers_ = std::move(receivers);
    if (defer_create_dictionary_) {
      pending_create_dictionary_ = std::move(callback);
      return;
    }
    zx::eventpair ep1, ep2;
    ZX_ASSERT(zx::eventpair::create(0, &ep1, &ep2) == ZX_OK);
    callback(zx::ok(std::move(ep1)));
  }

  void CopyDictionary(const zx::eventpair& dictionary,
                      fit::callback<void(zx::result<zx::eventpair>)> callback) override {
    if (defer_copy_) {
      pending_copy_ = std::move(callback);
      return;
    }
    zx::eventpair ep1, ep2;
    ZX_ASSERT(zx::eventpair::create(0, &ep1, &ep2) == ZX_OK);
    callback(zx::ok(std::move(ep1)));
  }

  // Defer invoking the create-dictionary callback instead of invoking it immediately in
  // `CreateDictionaryWith()`. Set to true by tests.
  bool defer_create_dictionary_ = false;

  // Stores the deferred create-dictionary callback. See `defer_create_dictionary_`.
  fit::callback<void(zx::result<zx::eventpair>)> pending_create_dictionary_;

  // Defer invoking the copy callback instead of invoking it immediately in `CopyDictionary()`.
  // Set to true by tests.
  bool defer_copy_ = false;

  // Stores the deferred copy callback. See `defer_copy_`.
  fit::callback<void(zx::result<zx::eventpair>)> pending_copy_;

  // When not ZX_OK, `DictionaryDirConnectorOpen()` fails with this status. Set by tests.
  zx_status_t dir_connector_open_status_ = ZX_OK;

  std::unordered_map<std::string, fidl::ClientEnd<fuchsia_component_runtime::DirReceiver>>
      receivers_;
};

class FakeElementControl final
    : public fidl::testing::WireTestBase<fuchsia_power_broker::ElementControl> {
 public:
  void RegisterDependencyToken(RegisterDependencyTokenRequestView request,
                               RegisterDependencyTokenCompleter::Sync& completer) override {
    completer.ReplySuccess();
  }
  void NotImplemented_(const std::string& name, ::fidl::CompleterBase& completer) override {
    ZX_PANIC("Unimplemented %s", name.c_str());
  }
  void handle_unknown_method(
      fidl::UnknownMethodMetadata<fuchsia_power_broker::ElementControl> metadata,
      fidl::UnknownMethodCompleter::Sync& completer) override {}
};

class FakeNodeManager : public TestNodeManagerBase {
 public:
  FakeNodeManager(async_dispatcher_t* dispatcher, fidl::WireClient<fuchsia_component::Realm> realm)
      : dispatcher_(dispatcher), realm_(std::move(realm)), dictionary_util_(dispatcher) {}

  zx::result<driver_manager::DriverHost*> CreateDriverHost(
      bool use_next_vdso, std::string_view driver_host_name_for_colocation) override {
    create_driver_host_calls_++;
    hosts_[std::string(driver_host_name_for_colocation)] = &driver_host_;
    return zx::ok(&driver_host_);
  }

  driver_manager::DriverHost* GetDriverHost(std::string_view name) override {
    if (hosts_.count(std::string(name))) {
      return hosts_[std::string(name)];
    }
    return nullptr;
  }

  void CreatePowerElement(
      std::optional<fidl::ClientEnd<fuchsia_power_broker::Topology>> topology_client,
      std::string_view name, fuchsia_power_broker::DependencyToken element_token,
      std::vector<fuchsia_power_broker::LevelDependency> deps,
      driver_manager::Collection for_collection,
      std::optional<fuchsia_power_broker::DependencyToken> cpu_token_override,
      std::optional<zx::eventpair> initial_lease_token, bool is_hermetic_power_test,
      fit::callback<void(zx::result<std::optional<driver_manager::PowerElementEndpoints>>)> cb)
      override {
    create_power_element_calls_++;
    last_topology_client_ = std::move(topology_client);
    last_element_token_ = std::move(element_token);
    last_deps_ = std::move(deps);
    last_cpu_token_override_ = std::move(cpu_token_override);
    last_initial_lease_ = std::move(initial_lease_token);
    if (defer_power_element_creation_) {
      power_element_callbacks_.push_back(std::move(cb));
      return;
    }
    CompletePowerElementCreation(std::move(cb));
  }

  void CompletePowerElementCreation(
      fit::callback<void(zx::result<std::optional<driver_manager::PowerElementEndpoints>>)> cb) {
    if (create_power_element_error_.has_value()) {
      cb(zx::error(*create_power_element_error_));
      return;
    }
    auto [control_client, control_server] =
        fidl::Endpoints<fuchsia_power_broker::ElementControl>::Create();
    auto [runner_client, runner_server] =
        fidl::Endpoints<fuchsia_power_broker::ElementRunner>::Create();
    element_controls_.AddBinding(dispatcher_, std::move(control_server), &fake_element_control_,
                                 fidl::kIgnoreBindingClosure);
    runners_.push_back(std::move(runner_client));
    zx::event token_copy;
    if (last_element_token_.has_value() && last_element_token_->is_valid()) {
      ZX_ASSERT(last_element_token_->duplicate(ZX_RIGHT_SAME_RIGHTS, &token_copy) == ZX_OK);
    } else {
      ZX_ASSERT(zx::event::create(0, &token_copy) == ZX_OK);
    }
    cb(zx::ok(driver_manager::PowerElementEndpoints{
        .element_control = std::move(control_client),
        .element_runner = std::move(runner_server),
        .power_element_token = std::move(token_copy),
    }));
  }

  int create_power_element_calls() const { return create_power_element_calls_; }
  void set_create_power_element_error(std::optional<zx_status_t> error) {
    create_power_element_error_ = error;
  }
  std::optional<zx::eventpair>& last_initial_lease() { return last_initial_lease_; }

  std::optional<fidl::ClientEnd<fuchsia_power_broker::Topology>>& last_topology_client() {
    return last_topology_client_;
  }

  const std::optional<fuchsia_power_broker::DependencyToken>& last_element_token() const {
    return last_element_token_;
  }

  const std::vector<fuchsia_power_broker::LevelDependency>& last_deps() const { return last_deps_; }

  const std::optional<fuchsia_power_broker::DependencyToken>& last_cpu_token_override() const {
    return last_cpu_token_override_;
  }

  void CloseDriverForNode(std::string node_name, zx_status_t status = ZX_OK) {
    driver_host_.CloseDriver(node_name, status);
  }

  FakeDriverHost& driver_host() { return driver_host_; }

  void AddClient(const std::string& node_name,
                 fidl::ClientEnd<fuchsia_component_runner::ComponentController> client) {
    stop_listeners_.emplace_back(dispatcher_, std::move(client));
  }

  void StoreComponentHandle(const std::string& node_name,
                            fidl::ServerEnd<fuchsia_component::Controller> controller) {
    controllers_.emplace(
        std::piecewise_construct, std::forward_as_tuple(node_name),
        std::forward_as_tuple(this, node_name, std::move(controller), dispatcher_));
  }

  void RemoveController(const std::string& name) { controllers_.erase(name); }

  driver_manager::DictionaryUtil& dictionary_util() override { return dictionary_util_; }

  int create_driver_host_calls() const { return create_driver_host_calls_; }
  void set_defer_power_element_creation(bool defer) { defer_power_element_creation_ = defer; }

  void set_start_error(std::optional<fuchsia_component::Error> error) { start_error_ = error; }
  std::optional<fuchsia_component::Error> start_error() const { return start_error_; }
  int start_calls() const { return start_calls_; }
  void RecordStartCall() { start_calls_++; }

  bool SuspendEnabled() override { return suspend_enabled_; }
  void set_suspend_enabled(bool enabled) { suspend_enabled_ = enabled; }

  void BindToUrl(driver_manager::Node& node, std::string_view driver_url_suffix,
                 std::shared_ptr<driver_manager::BindResultTracker> result_tracker) override {
    if (bind_to_url_handler_) {
      bind_to_url_handler_(node, driver_url_suffix, std::move(result_tracker));
      return;
    }
    if (result_tracker) {
      result_tracker->ReportNoBind();
    }
  }

  zx::result<> StartDriver(driver_manager::Node& node, std::string_view url,
                           fuchsia_driver_framework::DriverPackageType package_type) override {
    if (start_driver_handler_) {
      return start_driver_handler_(node, url, package_type);
    }
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  void set_bind_to_url_handler(
      fit::function<void(driver_manager::Node&, std::string_view,
                         std::shared_ptr<driver_manager::BindResultTracker>)>
          handler) {
    bind_to_url_handler_ = std::move(handler);
  }

  void set_start_driver_handler(
      fit::function<zx::result<>(driver_manager::Node&, std::string_view,
                                 fuchsia_driver_framework::DriverPackageType)>
          handler) {
    start_driver_handler_ = std::move(handler);
  }

  void set_defer_component_start(bool defer) { defer_component_start_ = defer; }
  bool defer_component_start() const { return defer_component_start_; }
  void DeferComponentStart(
      fidl::WireServer<fuchsia_component::Controller>::StartCompleter::Async completer) {
    pending_component_starts_.push_back(std::move(completer));
  }
  size_t pending_component_starts_count() const { return pending_component_starts_.size(); }
  void ReplyFirstComponentStartError(fuchsia_component::Error error) {
    ASSERT_FALSE(pending_component_starts_.empty());
    auto completer = std::move(pending_component_starts_.front());
    pending_component_starts_.erase(pending_component_starts_.begin());
    completer.ReplyError(error);
  }

  void RunFirstPendingPowerElementCallback() {
    ASSERT_FALSE(power_element_callbacks_.empty());
    auto cb = std::move(power_element_callbacks_.front());
    power_element_callbacks_.erase(power_element_callbacks_.begin());
    CompletePowerElementCreation(std::move(cb));
  }

  void RunPendingPowerElementCallbacks() {
    auto callbacks = std::move(power_element_callbacks_);
    power_element_callbacks_.clear();
    for (auto& cb : callbacks) {
      CompletePowerElementCreation(std::move(cb));
    }
  }

 private:
  async_dispatcher_t* dispatcher_;
  fidl::WireClient<fuchsia_component::Realm> realm_;
  std::list<StopListener> stop_listeners_;
  std::unordered_map<std::string, TestController> controllers_;
  FakeDriverHost driver_host_;
  FakeDictionaryUtil dictionary_util_;

  int create_driver_host_calls_ = 0;
  int create_power_element_calls_ = 0;
  FakeElementControl fake_element_control_;
  fidl::ServerBindingGroup<fuchsia_power_broker::ElementControl> element_controls_;
  std::vector<fidl::ClientEnd<fuchsia_power_broker::ElementRunner>> runners_;
  std::unordered_map<std::string, driver_manager::DriverHost*> hosts_;
  bool defer_power_element_creation_ = false;
  std::optional<zx_status_t> create_power_element_error_;
  std::optional<fuchsia_component::Error> start_error_;
  int start_calls_ = 0;
  bool defer_component_start_ = false;
  bool suspend_enabled_ = false;
  std::vector<fit::callback<void(zx::result<std::optional<driver_manager::PowerElementEndpoints>>)>>
      power_element_callbacks_;
  std::vector<fidl::WireServer<fuchsia_component::Controller>::StartCompleter::Async>
      pending_component_starts_;
  std::optional<fidl::ClientEnd<fuchsia_power_broker::Topology>> last_topology_client_;
  std::optional<fuchsia_power_broker::DependencyToken> last_element_token_;
  std::vector<fuchsia_power_broker::LevelDependency> last_deps_;
  std::optional<fuchsia_power_broker::DependencyToken> last_cpu_token_override_;
  std::optional<zx::eventpair> last_initial_lease_;
  fit::function<void(driver_manager::Node&, std::string_view,
                     std::shared_ptr<driver_manager::BindResultTracker>)>
      bind_to_url_handler_;
  fit::function<zx::result<>(driver_manager::Node&, std::string_view,
                             fuchsia_driver_framework::DriverPackageType)>
      start_driver_handler_;
};

void TestController::Destroy(DestroyCompleter::Sync& completer) {
  completer.Reply(fit::ok());
  // Post this as a task since the real component manager replies ok to indicate destroy has
  // started, not that it has completed. This will allow driver manager to see the ok response
  // before the controller closing.
  async::PostTask(dispatcher_, [this]() { parent_->RemoveController(name_); });
}

void TestController::Start(StartRequestView request, StartCompleter::Sync& completer) {
  parent_->RecordStartCall();
  if (parent_->defer_component_start()) {
    parent_->DeferComponentStart(completer.ToAsync());
    return;
  }
  if (auto error = parent_->start_error(); error.has_value()) {
    completer.ReplyError(*error);
    return;
  }
  completer.ReplySuccess();
}

class FakeDriver : public fidl::testing::TestBase<fuchsia_driver_host::Driver> {
 public:
  using StopCallback = fit::function<void()>;
  using HealthCheckCallback =
      fit::function<fit::result<fuchsia_driver_framework::HealthCheckError,
                                fuchsia_driver_framework::HealthCheckResponse>(
          const fuchsia_driver_framework::HealthCheckRequest&)>;

  FakeDriver(
      async_dispatcher_t* dispatcher, fidl::ServerEnd<fuchsia_driver_host::Driver> server_end,
      fidl::ClientEnd<fuchsia_driver_framework::Node> node, StopCallback stop_callback = []() {})
      : binding_(async_get_default_dispatcher(), std::move(server_end), this,
                 fidl::kIgnoreBindingClosure),
        node_(std::move(node)),
        stop_callback_(std::move(stop_callback)) {}

  void SetHealthCheckCallback(HealthCheckCallback cb) { health_check_callback_ = std::move(cb); }

  void Stop(StopCompleter::Sync& completer) override {
    stop_callback_();
    if (hang_on_health_check_) {
      return;
    }
    node_.reset();
    binding_.Close(ZX_OK);
  }

  void HealthCheck(HealthCheckRequest& request, HealthCheckCompleter::Sync& completer) override {
    if (close_on_health_check_.has_value()) {
      // Simulates the driver host crashing while the check is in flight: the channel is closed
      // through the binding and the detached completer is dropped without a reply.
      [[maybe_unused]] auto async_completer = completer.ToAsync();
      binding_.Close(*close_on_health_check_);
      return;
    }
    if (hang_on_health_check_) {
      // Simulates a wedged driver host: the request is parked and never answered unless the test
      // calls ReplyToPendingHealthCheck.
      pending_health_check_.emplace(completer.ToAsync());
      return;
    }
    if (health_check_callback_) {
      completer.Reply(health_check_callback_(request.request()));
      return;
    }
    completer.Reply(fit::ok(fuchsia_driver_framework::HealthCheckResponse{}));
  }

  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {
    printf("Not implemented: Driver::%s\n", name.c_str());
  }

  // Makes the next HealthCheck close the Driver channel with the error |epitaph| instead of
  // replying, as the driver host would on a crash.
  void SetCloseOnHealthCheck(zx_status_t epitaph) { close_on_health_check_ = epitaph; }

  // Makes HealthCheck requests hang (never reply) until ReplyToPendingHealthCheck is called, as
  // a wedged driver host would.
  void SetHangOnHealthCheck(bool hang) { hang_on_health_check_ = hang; }

  bool has_pending_health_check() const { return pending_health_check_.has_value(); }

  // Answers the parked HealthCheck with |result|.
  void ReplyToPendingHealthCheck(fit::result<fuchsia_driver_framework::HealthCheckError,
                                             fuchsia_driver_framework::HealthCheckResponse>
                                     result) {
    ASSERT_TRUE(pending_health_check_.has_value());
    pending_health_check_->Reply(std::move(result));
    pending_health_check_.reset();
  }

  zx::result<> SendHealthAlert(const fuchsia_driver_framework::HealthAlert& alert) {
    fidl::Arena arena;
    return zx::make_result(
        fidl::WireSendEvent(binding_)->OnHealthAlert(fidl::ToWire(arena, alert)).status());
  }

 private:
  fidl::ServerBinding<fuchsia_driver_host::Driver> binding_;
  fidl::ClientEnd<fuchsia_driver_framework::Node> node_;
  StopCallback stop_callback_;
  HealthCheckCallback health_check_callback_;
  std::optional<zx_status_t> close_on_health_check_;
  bool hang_on_health_check_ = false;
  std::optional<HealthCheckCompleter::Async> pending_health_check_;
};

struct StartDriverOptions {
  bool host_restart_on_crash = false;
  bool colocate = false;
  bool suspend_enabled = false;
  bool power_managed_dispatchers_enabled = false;
};

class Dfv2NodeTest : public DriverManagerTestBase {
 public:
  void SetUp() override {
    realm_ = std::make_unique<TestRealm>(dispatcher());

    auto client = realm_->Connect();
    node_manager = std::make_unique<FakeNodeManager>(
        dispatcher(), fidl::WireClient<fuchsia_component::Realm>(std::move(client), dispatcher()));
    DriverManagerTestBase::SetUp();
  }

  std::optional<zx::result<>> StartTestDriverWithResult(std::shared_ptr<driver_manager::Node> node,
                                                        StartDriverOptions options = {}) {
    std::vector<fuchsia_data::DictionaryEntry> program_entries = {
        {{
            .key = "binary",
            .value = std::make_unique<fuchsia_data::DictionaryValue>(
                fuchsia_data::DictionaryValue::WithStr("driver/library.so")),
        }},
        {{
            .key = "colocate",
            .value = std::make_unique<fuchsia_data::DictionaryValue>(
                fuchsia_data::DictionaryValue::WithStr(options.colocate ? "true" : "false")),
        }},
    };

    if (options.host_restart_on_crash) {
      program_entries.emplace_back(fuchsia_data::DictionaryEntry({
          .key = "host_restart_on_crash",
          .value = std::make_unique<fuchsia_data::DictionaryValue>(
              fuchsia_data::DictionaryValue::WithStr("true")),
      }));
    }

    if (options.suspend_enabled) {
      program_entries.emplace_back(fuchsia_data::DictionaryEntry({
          .key = "suspend_enabled",
          .value = std::make_unique<fuchsia_data::DictionaryValue>(
              fuchsia_data::DictionaryValue::WithStr("true")),
      }));
    }

    if (options.power_managed_dispatchers_enabled) {
      program_entries.emplace_back(fuchsia_data::DictionaryEntry({
          .key = "power_managed_dispatchers_enabled",
          .value = std::make_unique<fuchsia_data::DictionaryValue>(
              fuchsia_data::DictionaryValue::WithStr("true")),
      }));
    }

    auto [_, server_end] = fidl::Endpoints<fuchsia_io::Directory>::Create();

    auto start_info = fuchsia_component_runner::ComponentStartInfo{{
        .resolved_url = "fuchsia-boot:///#meta/test-driver.cm",
        .program = fuchsia_data::Dictionary{{.entries = std::move(program_entries)}},
        .outgoing_dir = std::move(server_end),
    }};

    auto component_controller_endpoints =
        fidl::Endpoints<fuchsia_component_runner::ComponentController>::Create();
    node_manager->AddClient(node->name(), std::move(component_controller_endpoints.client));

    if (!node->HasDriverComponentController()) {
      auto controller_endpoints = fidl::Endpoints<fuchsia_component::Controller>::Create();
      node_manager->StoreComponentHandle(node->name(), std::move(controller_endpoints.server));
      node->SetController(std::move(controller_endpoints.client));
    }

    auto start_result = std::make_shared<std::optional<zx::result<>>>();
    fidl::Arena arena;
    node->StartDriver(fidl::ToWire(arena, std::move(start_info)),
                      std::move(component_controller_endpoints.server),
                      [node, start_result](zx::result<> result) {
                        *start_result = result;
                        node->CompleteBind(result);
                      });
    RunLoopUntilIdle();
    return *start_result;
  }

  void StartTestDriver(std::shared_ptr<driver_manager::Node> node,
                       StartDriverOptions options = {}) {
    (void)StartTestDriverWithResult(std::move(node), std::move(options));
  }

 protected:
  class TestBootupTracker : public driver_manager::BootupTracker {
   public:
    TestBootupTracker(driver_manager::BindManager* manager, async_dispatcher_t* dispatcher)
        : BootupTracker(manager, dispatcher) {}
    void ResetBootupTimer() override {}
    bool IsUpdateDeadlineExceeded() const override { return false; }

    static std::shared_ptr<TestBootupTracker> Create(driver_manager::BindManager* manager,
                                                     async_dispatcher_t* dispatcher) {
      auto tracker = std::make_shared<TestBootupTracker>(manager, dispatcher);
      tracker->Start();
      tracker->WaitForBootup([weak = std::weak_ptr(tracker)]() {
        if (auto t = weak.lock()) {
          t->bootup_done_ = true;
        }
      });
      return tracker;
    }

    bool CheckBootupDone() {
      OnBootupTimeout();
      return bootup_done_;
    }

   private:
    bool bootup_done_ = false;
  };

  static bool IsPeerClosed(const zx::eventpair& peer) {
    zx_signals_t observed = 0;
    return peer.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite_past(), &observed) == ZX_OK &&
           (observed & ZX_EVENTPAIR_PEER_CLOSED) != 0;
  }

  void AttachComponentController(const std::shared_ptr<driver_manager::Node>& node) {
    auto endpoints = fidl::Endpoints<fuchsia_component::Controller>::Create();
    node_manager->StoreComponentHandle(node->name(), std::move(endpoints.server));
    node->SetController(std::move(endpoints.client));
  }

  static fuchsia_component_runner::ComponentStartInfo MakeComponentStartInfo(
      std::string_view url = "fuchsia-boot:///#meta/test-driver.cm", bool suspend_enabled = true) {
    std::vector<fuchsia_data::DictionaryEntry> program_entries = {
        {{
            .key = "binary",
            .value = std::make_unique<fuchsia_data::DictionaryValue>(
                fuchsia_data::DictionaryValue::WithStr("driver/library.so")),
        }},
    };
    if (suspend_enabled) {
      program_entries.push_back({{
          .key = "suspend_enabled",
          .value = std::make_unique<fuchsia_data::DictionaryValue>(
              fuchsia_data::DictionaryValue::WithStr("true")),
      }});
    }
    auto [_, outgoing_server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
    return fuchsia_component_runner::ComponentStartInfo{{
        .resolved_url = std::string(url),
        .program = fuchsia_data::Dictionary{{.entries = std::move(program_entries)}},
        .outgoing_dir = std::move(outgoing_server),
    }};
  }

  void StartViaComponentRunner(const std::shared_ptr<driver_manager::Node>& node,
                               const std::shared_ptr<TestBootupTracker>& tracker,
                               std::string_view url = "fuchsia-boot:///#meta/test-driver.cm") {
    std::string moniker = node->MakeComponentMoniker();
    tracker->NotifyNewStartRequest(moniker, std::string(url), node);
    auto cc_endpoints = fidl::Endpoints<fuchsia_component_runner::ComponentController>::Create();
    node_manager->AddClient(node->name(), std::move(cc_endpoints.client));
    driver_manager::StartedComponent started{
        .info = MakeComponentStartInfo(url),
        .component_controller = std::move(cc_endpoints.server),
    };
    node->OnComponentStarted(tracker, moniker, zx::ok(std::move(started)));
  }

  void RequestStartComponentForTest(
      const std::shared_ptr<driver_manager::Node>& node,
      const std::weak_ptr<driver_manager::BootupTracker>& tracker = {}, uint32_t handle_id = 1) {
    zx::event token;
    ASSERT_EQ(ZX_OK, zx::event::create(0, &token));
    node->RequestStartComponent({.handle = std::move(token), .id = handle_id},
                                node->MakeComponentMoniker(), tracker);
    RunLoopUntilIdle();
  }

  fidl::WireClient<fuchsia_device::Controller> StartPendingBind(
      const std::shared_ptr<driver_manager::Node>& node, std::optional<zx_status_t>& bind_status) {
    AttachComponentController(node);
    node_manager->set_bind_to_url_handler(
        [moniker = node->MakeComponentMoniker()](
            driver_manager::Node&, std::string_view,
            std::shared_ptr<driver_manager::BindResultTracker> result_tracker) {
          result_tracker->ReportSuccessfulBind(moniker, "fuchsia-boot:///#meta/test-driver.cm");
        });
    auto device_controller = ConnectToDeviceController(node);
    device_controller->Bind("test-driver")
        .ThenExactlyOnce([&](fidl::WireUnownedResult<fuchsia_device::Controller::Bind>& result) {
          ASSERT_TRUE(result.ok());
          bind_status = result->is_ok() ? ZX_OK : result->error_value();
        });
    RunLoopUntilIdle();
    EXPECT_FALSE(bind_status.has_value());
    return device_controller;
  }

  fidl::WireClient<fuchsia_device::Controller> ConnectToDeviceController(
      std::shared_ptr<driver_manager::Node> node) {
    zx::result device_controller_endpoints = fidl::CreateEndpoints<fuchsia_device::Controller>();
    EXPECT_EQ(device_controller_endpoints.status_value(), ZX_OK);
    device_controller_bindings_.AddBinding(dispatcher(),
                                           std::move(device_controller_endpoints->server),
                                           node.get(), fidl::kIgnoreBindingClosure);
    return {std::move(device_controller_endpoints->client), dispatcher()};
  }

  void StartTestDriverWithStartInfo(const std::shared_ptr<driver_manager::Node>& node,
                                    fuchsia_component_runner::wire::ComponentStartInfo start_info) {
    auto component_controller_endpoints =
        fidl::Endpoints<fuchsia_component_runner::ComponentController>::Create();
    node_manager->AddClient(node->name(), std::move(component_controller_endpoints.client));

    if (!node->HasDriverComponentController()) {
      auto controller_endpoints = fidl::Endpoints<fuchsia_component::Controller>::Create();
      node_manager->StoreComponentHandle(node->name(), std::move(controller_endpoints.server));
      node->SetController(std::move(controller_endpoints.client));
    }

    node->StartDriver(std::move(start_info), std::move(component_controller_endpoints.server),
                      [node](zx::result<> result) { node->CompleteBind(result); });
    RunLoopUntilIdle();
  }

  driver_manager::NodeManager* GetNodeManager() override { return node_manager.get(); }

  std::unique_ptr<FakeNodeManager> node_manager;

 private:
  std::unique_ptr<TestRealm> realm_;
  fidl::ServerBindingGroup<fuchsia_device::Controller> device_controller_bindings_;
};

TEST_F(Dfv2NodeTest, StartDriverWithNamespaceTopology) {
  auto node = CreateNode("test");

  node_manager->set_suspend_enabled(true);

  driver_runner::TestDirectory svc_dir(dispatcher());
  svc_dir.SetDirents({fidl::DiscoverableProtocolName<fuchsia_power_broker::Topology>});

  auto [svc_client, svc_server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
  svc_dir.Bind(std::move(svc_server));

  fidl::Arena arena;
  fidl::VectorView<fuchsia_component_runner::wire::ComponentNamespaceEntry> ns(arena, 1);
  ns[0] = fuchsia_component_runner::wire::ComponentNamespaceEntry::Builder(arena)
              .path("/svc")
              .directory(std::move(svc_client))
              .Build();

  fidl::VectorView<fuchsia_data::wire::DictionaryEntry> entries(arena, 1);
  entries[0] = {
      .key = fidl::StringView(arena, "suspend_enabled"),
      .value = fuchsia_data::wire::DictionaryValue::WithStr(arena, "true"),
  };
  auto program = fuchsia_data::wire::Dictionary::Builder(arena).entries(entries).Build();
  auto start_info = fuchsia_component_runner::wire::ComponentStartInfo::Builder(arena)
                        .resolved_url("fuchsia-boot:///#meta/test-driver.cm")
                        .ns(ns)
                        .program(program)
                        .Build();

  printf("Test: ns[0].directory is_valid: %d\n", start_info.ns()[0].directory().is_valid());

  StartTestDriverWithStartInfo(node, std::move(start_info));

  RunLoopUntilIdle();
  ASSERT_TRUE(node_manager->last_topology_client().has_value());
}

TEST_F(Dfv2NodeTest, StartDriverWithPowerDependencyOverrides) {
  auto node = CreateNode("test");

  zx::event cpu_token;
  ASSERT_EQ(zx::event::create(0, &cpu_token), ZX_OK);
  zx::event cpu_token_copy;
  ASSERT_EQ(cpu_token.duplicate(ZX_RIGHT_SAME_RIGHTS, &cpu_token_copy), ZX_OK);
  node->SetCpuTokenOverride(std::move(cpu_token_copy));

  zx::event dep_token;
  ASSERT_EQ(zx::event::create(0, &dep_token), ZX_OK);
  zx::event dep_token_copy;
  ASSERT_EQ(dep_token.duplicate(ZX_RIGHT_SAME_RIGHTS, &dep_token_copy), ZX_OK);

  std::vector<fuchsia_power_broker::LevelDependency> overrides;
  overrides.push_back(fuchsia_power_broker::LevelDependency{{
      .dependent_level = 1,
      .requires_token = std::move(dep_token_copy),
      .requires_level_by_preference = std::vector<uint8_t>{1},
  }});
  node->SetPowerDependencyOverrides(std::move(overrides));

  ASSERT_FALSE(node_manager->SuspendEnabled());
  ASSERT_TRUE(node->IsHermeticPowerTest());
  StartTestDriver(node, {.suspend_enabled = true});
  ASSERT_FALSE(node_manager->SuspendEnabled());
  ASSERT_TRUE(node->HasActivePowerElement());

  ASSERT_EQ(1u, node_manager->last_deps().size());
  ASSERT_TRUE(node_manager->last_deps()[0].requires_token().has_value());
  EXPECT_EQ(1u, node_manager->last_deps()[0].dependent_level());
  EXPECT_EQ((std::vector<uint8_t>{1}), node_manager->last_deps()[0].requires_level_by_preference());
  zx_info_handle_basic_t info;
  ASSERT_EQ(node_manager->last_deps()[0].requires_token()->get_info(ZX_INFO_HANDLE_BASIC, &info,
                                                                    sizeof(info), nullptr, nullptr),
            ZX_OK);
  zx_info_handle_basic_t expected_info;
  ASSERT_EQ(dep_token.get_info(ZX_INFO_HANDLE_BASIC, &expected_info, sizeof(expected_info), nullptr,
                               nullptr),
            ZX_OK);
  ASSERT_EQ(info.koid, expected_info.koid);

  ASSERT_TRUE(node_manager->last_cpu_token_override().has_value());
  ASSERT_EQ(node_manager->last_cpu_token_override()->get_info(ZX_INFO_HANDLE_BASIC, &info,
                                                              sizeof(info), nullptr, nullptr),
            ZX_OK);
  ASSERT_EQ(cpu_token.get_info(ZX_INFO_HANDLE_BASIC, &expected_info, sizeof(expected_info), nullptr,
                               nullptr),
            ZX_OK);
  ASSERT_EQ(info.koid, expected_info.koid);
}

TEST_F(Dfv2NodeTest, NodeTokenOverridesConstruction) {
  zx::event override_token;
  ASSERT_EQ(zx::event::create(0, &override_token), ZX_OK);
  zx::event override_token_copy;
  ASSERT_EQ(override_token.duplicate(ZX_RIGHT_SAME_RIGHTS, &override_token_copy), ZX_OK);

  zx_info_handle_basic_t expected_info;
  ASSERT_EQ(override_token.get_info(ZX_INFO_HANDLE_BASIC, &expected_info, sizeof(expected_info),
                                    nullptr, nullptr),
            ZX_OK);

  std::map<std::string, zx::event> overrides;
  overrides.emplace("test_node", std::move(override_token_copy));

  auto node = CreateNode("test_node", std::move(overrides));
  ASSERT_FALSE(node_manager->SuspendEnabled());
  ASSERT_TRUE(node->IsHermeticPowerTest());
  StartTestDriver(node, {.suspend_enabled = true});
  ASSERT_FALSE(node_manager->SuspendEnabled());
  ASSERT_TRUE(node->HasActivePowerElement());

  ASSERT_TRUE(node_manager->last_element_token().has_value());
  zx_info_handle_basic_t node_token_info;
  ASSERT_EQ(node_manager->last_element_token()->get_info(ZX_INFO_HANDLE_BASIC, &node_token_info,
                                                         sizeof(node_token_info), nullptr, nullptr),
            ZX_OK);
  ASSERT_EQ(node_token_info.koid, expected_info.koid);
}

TEST_F(Dfv2NodeTest, StartDriverRaceCondition) {
  auto parent = CreateNode("parent");
  StartTestDriver(parent);

  fuchsia_driver_framework::NodeAddArgs args;
  args.name() = "child1";
  args.driver_host() = "shared-host";

  zx::result node_controller_endpoints =
      fidl::CreateEndpoints<fuchsia_driver_framework::NodeController>();
  ASSERT_EQ(node_controller_endpoints.status_value(), ZX_OK);

  zx::result node_endpoints = fidl::CreateEndpoints<fuchsia_driver_framework::Node>();
  ASSERT_EQ(node_endpoints.status_value(), ZX_OK);

  std::shared_ptr<driver_manager::Node> child1;
  parent->AddChild(std::move(args), std::move(node_controller_endpoints->server),
                   std::move(node_endpoints->server),
                   [&child1](fit::result<fuchsia_driver_framework::wire::NodeError,
                                         std::shared_ptr<driver_manager::Node>>
                                 result) {
                     ASSERT_TRUE(result.is_ok());
                     child1 = std::move(result.value());
                   });

  fuchsia_driver_framework::NodeAddArgs args2;
  args2.name() = "child2";
  args2.driver_host() = "shared-host";

  zx::result node_controller_endpoints2 =
      fidl::CreateEndpoints<fuchsia_driver_framework::NodeController>();
  ASSERT_EQ(node_controller_endpoints2.status_value(), ZX_OK);

  zx::result node_endpoints2 = fidl::CreateEndpoints<fuchsia_driver_framework::Node>();
  ASSERT_EQ(node_endpoints2.status_value(), ZX_OK);

  std::shared_ptr<driver_manager::Node> child2;
  parent->AddChild(std::move(args2), std::move(node_controller_endpoints2->server),
                   std::move(node_endpoints2->server),
                   [&child2](fit::result<fuchsia_driver_framework::wire::NodeError,
                                         std::shared_ptr<driver_manager::Node>>
                                 result) {
                     ASSERT_TRUE(result.is_ok());
                     child2 = std::move(result.value());
                   });

  ASSERT_TRUE(child1);
  ASSERT_TRUE(child2);

  node_manager->set_suspend_enabled(true);
  node_manager->set_defer_power_element_creation(true);
  int initial_calls = node_manager->create_driver_host_calls();

  // Start both drivers.
  StartTestDriver(child1, {.suspend_enabled = true});
  StartTestDriver(child2, {.suspend_enabled = true});

  // Both should be waiting on power element creation.
  ASSERT_EQ(initial_calls, node_manager->create_driver_host_calls());

  // Run the callbacks.
  node_manager->RunPendingPowerElementCallbacks();
  RunLoopUntilIdle();

  // Only one driver host should be created.
  ASSERT_EQ(initial_calls + 1, node_manager->create_driver_host_calls());
}

TEST_F(Dfv2NodeTest, AddChildWithDuplicatePropertyKey) {
  auto node = CreateNode("test");
  StartTestDriver(node);
  ASSERT_TRUE(node->HasDriverComponent());
  ASSERT_EQ(driver_manager::NodeState::kRunning, node->GetNodeState());

  // Add child with two properties that share the same key. It should fail.
  zx::result node_controller_endpoints =
      fidl::CreateEndpoints<fuchsia_driver_framework::NodeController>();
  ASSERT_EQ(node_controller_endpoints.status_value(), ZX_OK);

  zx::result node_endpoints = fidl::CreateEndpoints<fuchsia_driver_framework::Node>();
  ASSERT_EQ(node_endpoints.status_value(), ZX_OK);

  fuchsia_driver_framework::NodeAddArgs args{
      {.name = "child",
       .properties2 = {{fdf::MakeProperty2("key", "value"), fdf::MakeProperty2("key", "value2")}}}};
  node->AddChild(std::move(args), std::move(node_controller_endpoints->server),
                 std::move(node_endpoints->server),
                 [](fit::result<fuchsia_driver_framework::wire::NodeError,
                                std::shared_ptr<driver_manager::Node>>
                        result) {
                   ASSERT_TRUE(result.is_error());
                   ASSERT_EQ(result.error_value(),
                             fuchsia_driver_framework::wire::NodeError::kDuplicatePropertyKeys);
                 });
}

TEST_F(Dfv2NodeTest, RemoveDuringFailedBind) {
  auto node = CreateNode("test");
  StartTestDriver(node);
  ASSERT_TRUE(node->HasDriverComponent());
  ASSERT_EQ(driver_manager::NodeState::kRunning, node->GetNodeState());

  node->Remove(driver_manager::RemovalSet::kAll, nullptr);
  RunLoopUntilIdle();

  ASSERT_EQ(driver_manager::NodeState::kWaitingOnDriver, node->GetNodeState());

  node->CompleteBind(zx::error(ZX_ERR_NOT_FOUND));
  RunLoopUntilIdle();
  ASSERT_FALSE(node->HasDriverComponent());
  ASSERT_EQ(driver_manager::NodeState::kDestroyed, node->GetNodeState());
}

TEST_F(Dfv2NodeTest, TestEvaluateRematchFlags) {
  auto node = CreateNode("plain");
  ASSERT_FALSE(node->EvaluateRematchFlags(
      fuchsia_driver_development::RestartRematchFlags::kRequested, "some-url"));
  ASSERT_TRUE(
      node->EvaluateRematchFlags(fuchsia_driver_development::RestartRematchFlags::kRequested |
                                     fuchsia_driver_development::RestartRematchFlags::kNonRequested,
                                 "some-url"));

  auto parent_1 = CreateNode("p1");
  auto parent_2 = CreateNode("p2");

  auto composite = CreateCompositeNode("composite", {parent_1, parent_2}, {{}, {}},
                                       /* primary_index */ 0);

  ASSERT_FALSE(composite->EvaluateRematchFlags(
      fuchsia_driver_development::RestartRematchFlags::kRequested |
          fuchsia_driver_development::RestartRematchFlags::kNonRequested,
      "some-url"));
}

TEST_F(Dfv2NodeTest, RemoveCompositeNodeForRebind) {
  auto parent_node_1 = CreateNode("parent_1");
  StartTestDriver(parent_node_1);
  ASSERT_TRUE(parent_node_1->HasDriverComponent());
  ASSERT_EQ(driver_manager::NodeState::kRunning, parent_node_1->GetNodeState());

  auto parent_node_2 = CreateNode("parent_2");
  StartTestDriver(parent_node_2);
  ASSERT_TRUE(parent_node_2->HasDriverComponent());
  ASSERT_EQ(driver_manager::NodeState::kRunning, parent_node_2->GetNodeState());

  auto composite = CreateCompositeNode("composite", {parent_node_1, parent_node_2}, {{}, {}});
  StartTestDriver(composite);
  ASSERT_TRUE(composite->HasDriverComponent());
  ASSERT_EQ(driver_manager::NodeState::kRunning, composite->GetNodeState());

  ASSERT_EQ(1u, parent_node_1->children().size());
  ASSERT_EQ(1u, parent_node_2->children().size());

  auto remove_callback_succeeded = false;
  composite->RemoveCompositeNodeForRebind([&remove_callback_succeeded](zx::result<> result) {
    if (result.is_ok()) {
      remove_callback_succeeded = true;
    }
  });
  RunLoopUntilIdle();
  ASSERT_EQ(driver_manager::NodeState::kWaitingOnDriver, composite->GetNodeState());
  ASSERT_EQ(driver_manager::ShutdownIntent::kRebindComposite, composite->shutdown_intent());

  node_manager->CloseDriverForNode("composite");
  RunLoopUntilIdle();
  ASSERT_TRUE(remove_callback_succeeded);

  ASSERT_EQ(driver_manager::NodeState::kDestroyed, composite->GetNodeState());
}

// Verify that we receives a callback for composite rebind if the node is deallocated
// before shutdown is complete.
TEST_F(Dfv2NodeTest, RemoveCompositeNodeForRebind_Dealloc) {
  auto parent_node_1 = CreateNode("parent_1");
  StartTestDriver(parent_node_1);
  ASSERT_TRUE(parent_node_1->HasDriverComponent());
  ASSERT_EQ(driver_manager::NodeState::kRunning, parent_node_1->GetNodeState());

  auto parent_node_2 = CreateNode("parent_2");
  StartTestDriver(parent_node_2);
  ASSERT_TRUE(parent_node_2->HasDriverComponent());
  ASSERT_EQ(driver_manager::NodeState::kRunning, parent_node_2->GetNodeState());

  auto composite = CreateCompositeNode("composite", {parent_node_1, parent_node_2}, {{}, {}});
  StartTestDriver(composite);
  ASSERT_TRUE(composite->HasDriverComponent());
  ASSERT_EQ(driver_manager::NodeState::kRunning, composite->GetNodeState());

  ASSERT_EQ(1u, parent_node_1->children().size());
  ASSERT_EQ(1u, parent_node_2->children().size());

  bool is_cancelled = false;
  composite->RemoveCompositeNodeForRebind([&is_cancelled](zx::result<> result) {
    if (result.is_error()) {
      is_cancelled = result.error_value() == ZX_ERR_CANCELED;
    }
  });
  RunLoopUntilIdle();
  ASSERT_EQ(driver_manager::NodeState::kWaitingOnDriver, composite->GetNodeState());
  ASSERT_EQ(driver_manager::ShutdownIntent::kRebindComposite, composite->shutdown_intent());

  parent_node_1.reset();
  parent_node_2.reset();
  composite.reset();
  RunLoopUntilIdle();
  ASSERT_TRUE(is_cancelled);
}

TEST_F(Dfv2NodeTest, RestartOnCrashComposite) {
  auto parent_node_1 = CreateNode("parent_1");
  StartTestDriver(parent_node_1);
  ASSERT_TRUE(parent_node_1->HasDriverComponent());
  ASSERT_EQ(driver_manager::NodeState::kRunning, parent_node_1->GetNodeState());

  auto parent_node_2 = CreateNode("parent_2");
  StartTestDriver(parent_node_2);
  ASSERT_TRUE(parent_node_2->HasDriverComponent());
  ASSERT_EQ(driver_manager::NodeState::kRunning, parent_node_2->GetNodeState());

  auto composite = CreateCompositeNode("composite", {parent_node_1, parent_node_2}, {{}, {}});
  StartTestDriver(composite, {.host_restart_on_crash = true});

  ASSERT_TRUE(composite->HasDriverComponent());
  ASSERT_EQ(driver_manager::NodeState::kRunning, composite->GetNodeState());

  ASSERT_EQ(1u, parent_node_1->children().size());
  ASSERT_EQ(1u, parent_node_2->children().size());

  // Simulate a crash by closing the driver side of channels.
  node_manager->CloseDriverForNode("composite", ZX_ERR_PEER_CLOSED);
  RunLoopUntilIdle();

  // The node manager should NOT have been asked to reboot the system.
  ASSERT_FALSE(node_manager->reboot_system_called_);

  // The node should come back to running state.
  ASSERT_EQ(driver_manager::NodeState::kRunning, composite->GetNodeState());
}

TEST_F(Dfv2NodeTest, RebootOnCrash) {
  auto parent_node = CreateNode("parent");
  StartTestDriver(parent_node, {.host_restart_on_crash = false});
  ASSERT_TRUE(parent_node->HasDriverComponent());
  ASSERT_EQ(driver_manager::NodeState::kRunning, parent_node->GetNodeState());

  // Simulate a crash by closing the driver side of channels.
  node_manager->CloseDriverForNode("parent", ZX_ERR_PEER_CLOSED);
  RunLoopUntilIdle();

  // The node manager should have been asked to reboot the system.
  ASSERT_TRUE(node_manager->reboot_system_called_);
}

TEST_F(Dfv2NodeTest, NoRebootOnCleanClose) {
  auto parent_node = CreateNode("parent");
  StartTestDriver(parent_node, {.host_restart_on_crash = false});
  ASSERT_TRUE(parent_node->HasDriverComponent());
  ASSERT_EQ(driver_manager::NodeState::kRunning, parent_node->GetNodeState());

  // Simulate a clean channel closure (non-crash) by closing with ZX_OK.
  node_manager->CloseDriverForNode("parent", ZX_OK);
  RunLoopUntilIdle();

  // The node manager should NOT have been asked to reboot the system.
  ASSERT_FALSE(node_manager->reboot_system_called_);
}

TEST_F(Dfv2NodeTest, NoRebootOnCanceledClose) {
  auto parent_node = CreateNode("parent");
  StartTestDriver(parent_node, {.host_restart_on_crash = false});
  ASSERT_TRUE(parent_node->HasDriverComponent());
  ASSERT_EQ(driver_manager::NodeState::kRunning, parent_node->GetNodeState());

  // Simulate a local cancellation (non-crash) by closing with ZX_ERR_CANCELED.
  node_manager->CloseDriverForNode("parent", ZX_ERR_CANCELED);
  RunLoopUntilIdle();

  // The node manager should NOT have been asked to reboot the system.
  ASSERT_FALSE(node_manager->reboot_system_called_);
}

TEST_F(Dfv2NodeTest, ColocatedChildCrashNoReboot) {
  auto parent_node = CreateNode("parent");
  StartTestDriver(parent_node, {.host_restart_on_crash = false, .colocate = false});
  ASSERT_TRUE(parent_node->HasDriverComponent());
  ASSERT_EQ(driver_manager::NodeState::kRunning, parent_node->GetNodeState());

  auto child_node = CreateNode("child", parent_node);
  StartTestDriver(child_node, {.host_restart_on_crash = false, .colocate = true});
  ASSERT_TRUE(child_node->HasDriverComponent());
  ASSERT_EQ(driver_manager::NodeState::kRunning, child_node->GetNodeState());

  // Simulate a crash of the child driver by closing the child's channel with an error.
  node_manager->CloseDriverForNode("child", ZX_ERR_PEER_CLOSED);
  RunLoopUntilIdle();

  // The node manager should NOT have been asked to reboot the system.
  ASSERT_FALSE(node_manager->reboot_system_called_);
}

TEST_F(Dfv2NodeTest, TestCompositeNodeProperties) {
  const char* kParent1Name = "parent-1";
  const std::vector<fuchsia_driver_framework::NodeProperty2> kParent1NodeProperties{
      fdf::MakeProperty2("test-key-1", 2u)};
  const char* kParent2Name = "parent-2";
  const std::vector<fuchsia_driver_framework::NodeProperty2> kParent2NodeProperties{
      fdf::MakeProperty2("test-key-2", "test=value")};
  auto parent_1 = CreateNode(kParent1Name);
  parent_1->InitializeSelfResource(kParent1NodeProperties);
  auto parent_1_self = parent_1->GetSelfResource();
  ASSERT_TRUE(parent_1_self.has_value());
  EXPECT_TRUE(parent_1_self.value()->is_self_resource());

  auto parent_2 = CreateNode(kParent2Name);
  parent_2->InitializeSelfResource(kParent2NodeProperties);
  auto parent_2_self = parent_2->GetSelfResource();
  ASSERT_TRUE(parent_2_self.has_value());
  EXPECT_TRUE(parent_2_self.value()->is_self_resource());

  std::vector<fuchsia_driver_framework::NodePropertyEntry2> parent_properties;
  parent_properties.emplace_back(kParent1Name, kParent1NodeProperties);
  parent_properties.emplace_back(kParent2Name, kParent2NodeProperties);
  auto composite = CreateCompositeNode("composite", {parent_1, parent_2}, parent_properties,
                                       /* primary_index */ 0);

  // Verify primary parent properties. Primary parent should be parent 1.
  const auto& primary_parent_node_properties = composite->GetNodeProperties();
  ASSERT_TRUE(primary_parent_node_properties.has_value());
  ASSERT_EQ(1ul, primary_parent_node_properties->size());

  const auto& primary_parent_node_property_1 = primary_parent_node_properties.value()[0];
  ASSERT_EQ(kParent1NodeProperties[0].key(), primary_parent_node_property_1.key());
  ASSERT_EQ(kParent1NodeProperties[0].value().int_value().value(),
            primary_parent_node_property_1.value().int_value().value());

  // Verify parent 1 properties.
  const auto& parent_1_node_properties = composite->GetNodeProperties(kParent1Name);
  ASSERT_TRUE(parent_1_node_properties.has_value());
  ASSERT_EQ(1ul, parent_1_node_properties->size());

  const auto& parent_1_node_property_1 = parent_1_node_properties.value()[0];
  ASSERT_EQ(kParent1NodeProperties[0].key(), parent_1_node_property_1.key());
  ASSERT_TRUE(parent_1_node_property_1.value().int_value().has_value());
  ASSERT_EQ(kParent1NodeProperties[0].value().int_value().value(),
            parent_1_node_property_1.value().int_value().value());

  // Verify parent 2 properties.
  const auto& parent_2_node_properties = composite->GetNodeProperties(kParent2Name);
  ASSERT_TRUE(parent_2_node_properties.has_value());
  ASSERT_EQ(1ul, parent_2_node_properties->size());

  const auto& parent_2_node_property_1 = parent_2_node_properties.value()[0];
  ASSERT_EQ(kParent2NodeProperties[0].key(), parent_2_node_property_1.key());
  ASSERT_TRUE(parent_2_node_property_1.value().string_value().has_value());
  ASSERT_EQ(kParent2NodeProperties[0].value().string_value().value(),
            parent_2_node_property_1.value().string_value().value());
}

// Verify Node::UnbindChildren() unbinds all of the children of a node with zero child.
TEST_F(Dfv2NodeTest, UnbindChildrenZeroChildren) {
  auto parent = CreateNode("parent");
  auto device_controller = ConnectToDeviceController(parent);

  ASSERT_TRUE(parent->children().empty());
  device_controller->UnbindChildren().ThenExactlyOnce(
      [](auto& result) { ASSERT_EQ(result.status(), ZX_OK); });
  ASSERT_TRUE(RunLoopUntilIdle());
  ASSERT_TRUE(parent->children().empty());
}

// Verify Node::UnbindChildren() unbinds all of the children of a node with one child.
TEST_F(Dfv2NodeTest, UnbindChildrenOneChild) {
  auto parent = CreateNode("parent");
  auto child = CreateNode("child", parent);
  auto device_controller = ConnectToDeviceController(parent);

  ASSERT_EQ(parent->children().size(), 1u);
  device_controller->UnbindChildren().ThenExactlyOnce(
      [](auto& result) { ASSERT_EQ(result.status(), ZX_OK); });
  ASSERT_TRUE(RunLoopUntilIdle());
  ASSERT_TRUE(parent->children().empty());
}

// Verify Node::UnbindChildren() unbinds all of the children of a node with one child that has a
// driver bound to it.
TEST_F(Dfv2NodeTest, UnbindChildrenOneBoundChild) {
  const std::string kChildNodeName = "child";

  auto parent = CreateNode("parent");
  auto child = CreateNode(kChildNodeName, parent);
  StartTestDriver(child);
  ASSERT_TRUE(child->HasDriverComponent());
  auto device_controller = ConnectToDeviceController(parent);

  // Get the driver so that the test can properly close the driver's connection when the driver
  // receives a Stop fidl request.
  auto [driver_server, node_client] = node_manager->driver_host().TakeDriver(kChildNodeName);
  FakeDriver driver{dispatcher(), std::move(driver_server), std::move(node_client)};

  ASSERT_EQ(parent->children().size(), 1u);
  device_controller->UnbindChildren().ThenExactlyOnce(
      [](auto& result) { ASSERT_EQ(result.status(), ZX_OK); });
  ASSERT_TRUE(RunLoopUntilIdle());
  ASSERT_TRUE(parent->children().empty());
}

// Verify Node::UnbindChildren() unbinds all of the children of a node with four children.
TEST_F(Dfv2NodeTest, UnbindChildrenFourChildren) {
  const size_t kNumChildren = 4;

  auto parent = CreateNode("parent");
  std::vector<std::shared_ptr<driver_manager::Node>> children;
  for (size_t i = 0; i < kNumChildren; ++i) {
    children.emplace_back(CreateNode("child-" + std::to_string(i), parent));
  }
  auto device_controller = ConnectToDeviceController(parent);

  ASSERT_EQ(parent->children().size(), kNumChildren);
  device_controller->UnbindChildren().ThenExactlyOnce(
      [](auto& result) { ASSERT_EQ(result.status(), ZX_OK); });
  ASSERT_TRUE(RunLoopUntilIdle());
  ASSERT_TRUE(parent->children().empty());
}

// Verify that multiple requests to Node::UnbindChildren() will succeed. Both of these requests
// are sent before the node can complete either.
TEST_F(Dfv2NodeTest, UnbindChildrenMultipleCalls) {
  auto parent = CreateNode("parent");
  auto child = CreateNode("child", parent);
  auto device_controller = ConnectToDeviceController(parent);

  ASSERT_EQ(parent->children().size(), 1u);
  size_t unbind_children_complete_count = 0;
  device_controller->UnbindChildren().ThenExactlyOnce(
      [&unbind_children_complete_count](auto& result) {
        ASSERT_EQ(result.status(), ZX_OK);
        unbind_children_complete_count += 1;
      });
  device_controller->UnbindChildren().ThenExactlyOnce(
      [&unbind_children_complete_count](auto& result) {
        ASSERT_EQ(result.status(), ZX_OK);
        unbind_children_complete_count += 1;
      });
  ASSERT_TRUE(RunLoopUntilIdle());
  ASSERT_EQ(unbind_children_complete_count, 2u);
  ASSERT_TRUE(parent->children().empty());
}

// Verify that Node::AddChild() fails when a node is in the middle of unbinding children.
// TODO(https://fxbug.dev/333783189): Re-enable flaky test case.
TEST_F(Dfv2NodeTest, DISABLED_UnbindChildrenFailAddChild) {
  const std::string kChildNode1Name = "child-1";

  auto parent = CreateNode("parent");
  auto child_1 = CreateNode(kChildNode1Name, parent);
  StartTestDriver(child_1);
  ASSERT_TRUE(child_1->HasDriverComponent());
  auto device_controller = ConnectToDeviceController(parent);

  // Get the driver so that the test can prevent Node::UnbindChildren() from fully completing by
  // pausing TestDriver::Stop(). The driver will live on a separate thread in order to not block
  // the main thread while the driver waits to complete stopping.
  async::Loop driver_loop{&kAsyncLoopConfigNoAttachToCurrentThread};
  ASSERT_EQ(driver_loop.StartThread("driver"), ZX_OK);
  auto [driver_server, node_client] = node_manager->driver_host().TakeDriver(kChildNode1Name);
  auto complete_stop = std::make_shared<libsync::Completion>();
  async_patterns::TestDispatcherBound<FakeDriver> driver{
      driver_loop.dispatcher(),       std::in_place,
      async_patterns::PassDispatcher, std::move(driver_server),
      std::move(node_client),         [complete_stop]() {
        complete_stop->Wait(); }};

  ASSERT_EQ(parent->children().size(), 1u);
  device_controller->UnbindChildren().ThenExactlyOnce(
      [](auto& result) { ASSERT_EQ(result.status(), ZX_OK); });

  ASSERT_TRUE(RunLoopUntilIdle());
  // At this point, the node has received the UnbindChildren request and is waiting for child-1's
  // driver to fully stop.

  // Fail to add a second child.
  zx::result node_controller_endpoints =
      fidl::CreateEndpoints<fuchsia_driver_framework::NodeController>();
  ASSERT_EQ(node_controller_endpoints.status_value(), ZX_OK);
  zx::result node_endpoints = fidl::CreateEndpoints<fuchsia_driver_framework::Node>();
  ASSERT_EQ(node_endpoints.status_value(), ZX_OK);
  fuchsia_driver_framework::NodeAddArgs args{{.name = "child-2"}};
  parent->AddChild(std::move(args), std::move(node_controller_endpoints->server),
                   std::move(node_endpoints->server),
                   [](fit::result<fuchsia_driver_framework::wire::NodeError,
                                  std::shared_ptr<driver_manager::Node>>
                          result) {
                     ASSERT_TRUE(result.is_error());
                     ASSERT_EQ(
                         result.error_value(),
                         fuchsia_driver_framework::wire::NodeError::kUnbindChildrenInProgress);
                   });

  // Let the driver complete stopping.
  complete_stop->Signal();
  // Wait for the driver to complete stopping.
  driver.SyncCall([](FakeDriver* driver) {});

  // Let Node::UnbindChildren() complete.
  ASSERT_TRUE(RunLoopUntilIdle());

  ASSERT_TRUE(parent->children().empty());
}

// Verify `Node::ScheduleUnbind` will unbind a node that is bound to a driver.
TEST_F(Dfv2NodeTest, ScheduleUnbind) {
  const std::string kNodeName = "test";

  auto node = CreateNode(kNodeName);
  StartTestDriver(node);
  ASSERT_TRUE(node->HasDriverComponent());

  // Get the driver so that the test can properly close the driver's connection when the driver
  // receives a Stop fidl request.
  auto [driver_server, node_client] = node_manager->driver_host().TakeDriver(kNodeName);
  FakeDriver driver{dispatcher(), std::move(driver_server), std::move(node_client)};

  auto device_controller = ConnectToDeviceController(node);
  device_controller->ScheduleUnbind().ThenExactlyOnce(
      [](auto& result) { ASSERT_EQ(result.status(), ZX_OK); });
  RunLoopUntilIdle();
  ASSERT_FALSE(node->HasDriverComponent());
}

TEST_F(Dfv2NodeTest, PrepareDictionaryComposite) {
  auto node = CreateNode("test");
  StartTestDriver(node);
  ASSERT_TRUE(node->HasDriverComponent());
  ASSERT_EQ(driver_manager::NodeState::kRunning, node->GetNodeState());

  // Parent 1
  auto [controller1, server1] = fidl::Endpoints<fuchsia_driver_framework::NodeController>::Create();
  auto [node1, node_server1] = fidl::Endpoints<fuchsia_driver_framework::Node>::Create();

  fuchsia_driver_framework::NodeAddArgs args_p1;
  args_p1.name("parent_1");

  fuchsia_component_decl::OfferService service_decl_1;
  service_decl_1.source_name("service_1");
  service_decl_1.target_name("service_1");
  service_decl_1.renamed_instances(std::vector<::fuchsia_component_decl::NameMapping>{
      fuchsia_component_decl::NameMapping("default", "default")});
  service_decl_1.source_instance_filter(std::vector<std::string>{"default"});

  fuchsia_driver_framework::Offer offer_1_fidl =
      fuchsia_driver_framework::Offer::WithDictionaryOffer(
          fuchsia_component_decl::Offer::WithService(service_decl_1));

  args_p1.offers2(std::vector{std::move(offer_1_fidl)});
  {
    zx::eventpair ep1, ep2;
    ASSERT_EQ(ZX_OK, zx::eventpair::create(0, &ep1, &ep2));
    args_p1.offers_dictionary(std::move(ep1));
  }

  std::shared_ptr<driver_manager::Node> parent_node_1;
  node->AddChild(
      std::move(args_p1), std::move(server1), std::move(node_server1),
      [&](fit::result<fuchsia_driver_framework::NodeError, std::shared_ptr<driver_manager::Node>>
              result) {
        if (result.is_error()) {
          fdf_log::info("result {}", result.error_value());
        }

        ASSERT_TRUE(result.is_ok());
        parent_node_1 = result.value();
      });

  RunLoopUntilIdle();

  // Parent 2
  auto [controller2, server2] = fidl::Endpoints<fuchsia_driver_framework::NodeController>::Create();
  auto [node2, node_server2] = fidl::Endpoints<fuchsia_driver_framework::Node>::Create();

  fuchsia_driver_framework::NodeAddArgs args_p2;
  args_p2.name("parent_2");

  fuchsia_component_decl::OfferService service_decl_2;
  service_decl_2.source_name("service_2");
  service_decl_2.target_name("service_2");
  service_decl_2.renamed_instances(std::vector<::fuchsia_component_decl::NameMapping>{
      fuchsia_component_decl::NameMapping("default", "default")});
  service_decl_2.source_instance_filter(std::vector<std::string>{"default"});

  fuchsia_driver_framework::Offer offer_2_fidl =
      fuchsia_driver_framework::Offer::WithDictionaryOffer(
          fuchsia_component_decl::Offer::WithService(service_decl_2));

  args_p2.offers2(std::vector{std::move(offer_2_fidl)});
  {
    zx::eventpair ep1, ep2;
    ASSERT_EQ(ZX_OK, zx::eventpair::create(0, &ep1, &ep2));
    args_p2.offers_dictionary(std::move(ep1));
  }

  std::shared_ptr<driver_manager::Node> parent_node_2;
  node->AddChild(
      std::move(args_p2), std::move(server2), std::move(node_server2),
      [&](fit::result<fuchsia_driver_framework::NodeError, std::shared_ptr<driver_manager::Node>>
              result) {
        if (result.is_error()) {
          fdf_log::info("result {}", result.error_value());
        }
        ASSERT_TRUE(result.is_ok());
        parent_node_2 = result.value();
      });

  RunLoopUntilIdle();

  ASSERT_TRUE(parent_node_1);
  ASSERT_TRUE(parent_node_2);

  // Create Composite
  auto composite = CreateCompositeNode("composite", {parent_node_1, parent_node_2}, {{}, {}});

  // Verify composite has offers
  ASSERT_FALSE(composite->offers().empty());

  // Call PrepareDictionary
  bool callback_called = false;
  composite->PrepareDictionary([&](zx::result<> result) {
    ASSERT_TRUE(result.is_ok());
    callback_called = true;
  });

  RunLoopUntilIdle();
  ASSERT_TRUE(callback_called);

  // Verify that CreateDictionaryWith was called with correct receivers
  auto& util = static_cast<FakeNodeManager*>(GetNodeManager())->dictionary_util();
  auto& fake_util = static_cast<FakeDictionaryUtil&>(util);

  ASSERT_EQ(fake_util.receivers_.size(), 2u);
  ASSERT_TRUE(fake_util.receivers_.count("service_1"));
  ASSERT_TRUE(fake_util.receivers_.count("service_2"));
}

// Verify that if a parent node is freed before the asynchronous dictionary setup for its child
// completes, it fails gracefully and does not cause a use-after-free.
TEST_F(Dfv2NodeTest, AddChildOffersDictionaryParentFreedBeforeCreateDictionaryReply) {
  bool destroyed = false;
  std::shared_ptr<driver_manager::Node> parent(
      new driver_manager::Node("P", root(), GetNodeManager(), dispatcher()),
      [&destroyed](driver_manager::Node* p) {
        delete p;
        destroyed = true;
      });
  parent->AddToDevfsForTesting(root_devnode());
  parent->devfs_device().publish();
  std::weak_ptr<driver_manager::Node> weak_parent = parent;

  auto& fake_util = static_cast<FakeDictionaryUtil&>(node_manager->dictionary_util());
  fake_util.defer_create_dictionary_ = true;

  // NodeAddArgs with a DictionaryOffer + offers_dictionary token, and no
  // fdf::Node server end so that child creation takes the Bind path.
  fuchsia_driver_framework::NodeAddArgs args;
  args.name("C");
  fuchsia_component_decl::OfferService svc;
  svc.source_name("svc");
  svc.target_name("svc");
  svc.renamed_instances(std::vector<fuchsia_component_decl::NameMapping>{
      fuchsia_component_decl::NameMapping("default", "default")});
  svc.source_instance_filter(std::vector<std::string>{"default"});
  args.offers2(std::vector{fuchsia_driver_framework::Offer::WithDictionaryOffer(
      fuchsia_component_decl::Offer::WithService(svc))});
  {
    zx::eventpair ep1, ep2;
    ASSERT_EQ(ZX_OK, zx::eventpair::create(0, &ep1, &ep2));
    args.offers_dictionary(std::move(ep1));
  }

  bool result_seen = false;
  parent->AddChild(
      std::move(args), /*controller=*/{}, /*node=*/{},
      [&](fit::result<fuchsia_driver_framework::NodeError, std::shared_ptr<driver_manager::Node>>) {
        result_seen = true;
      });
  RunLoopUntilIdle();

  // CreateDictionaryWith was deferred, so child creation is still pending.
  ASSERT_FALSE(result_seen);
  ASSERT_TRUE(static_cast<bool>(fake_util.pending_create_dictionary_));

  // Free the parent.
  parent.reset();
  RunLoopUntilIdle();
  ASSERT_TRUE(weak_parent.expired());
  ASSERT_TRUE(destroyed);

  // Complete the dictionary creation. Finishing the child must notice that the parent is gone.
  auto cb = std::move(fake_util.pending_create_dictionary_);
  zx::eventpair dictionary, dictionary_peer;
  ASSERT_EQ(ZX_OK, zx::eventpair::create(0, &dictionary, &dictionary_peer));
  cb(zx::ok(std::move(dictionary)));
  RunLoopUntilIdle();
  EXPECT_TRUE(result_seen);
}

// Verify that AddChild fails if a dictionary offer can't be opened, rather than adding a node whose
// dictionary offers are broken.
TEST_F(Dfv2NodeTest, AddChildFailsIfDictionaryOfferCannotBeOpened) {
  auto node = CreateNode("test");

  auto& fake_util = static_cast<FakeDictionaryUtil&>(node_manager->dictionary_util());
  fake_util.dir_connector_open_status_ = ZX_ERR_UNAVAILABLE;

  fuchsia_driver_framework::NodeAddArgs args;
  args.name("child");
  fuchsia_component_decl::OfferService svc;
  svc.source_name("svc");
  svc.target_name("svc");
  svc.renamed_instances(std::vector<fuchsia_component_decl::NameMapping>{
      fuchsia_component_decl::NameMapping("default", "default")});
  svc.source_instance_filter(std::vector<std::string>{"default"});
  args.offers2(std::vector{fuchsia_driver_framework::Offer::WithDictionaryOffer(
      fuchsia_component_decl::Offer::WithService(svc))});
  {
    zx::eventpair ep1, ep2;
    ASSERT_EQ(ZX_OK, zx::eventpair::create(0, &ep1, &ep2));
    args.offers_dictionary(std::move(ep1));
  }

  std::optional<
      fit::result<fuchsia_driver_framework::NodeError, std::shared_ptr<driver_manager::Node>>>
      result;
  node->AddChild(
      std::move(args), /*controller=*/{}, /*node=*/{},
      [&](fit::result<fuchsia_driver_framework::NodeError, std::shared_ptr<driver_manager::Node>>
              add_result) { result = std::move(add_result); });
  RunLoopUntilIdle();

  ASSERT_TRUE(result.has_value());
  ASSERT_TRUE(result->is_error());
  EXPECT_EQ(result->error_value(), fuchsia_driver_framework::NodeError::kInternal);
  EXPECT_TRUE(node->children().empty());
  EXPECT_TRUE(fake_util.receivers_.empty());
}

TEST_F(Dfv2NodeTest, ProvideAndRemoveResource) {
  auto node = CreateNode("test-node");

  auto [node_client_end, node_server_end] =
      fidl::Endpoints<fuchsia_driver_framework::Node>::Create();
  auto binding = fidl::BindServer(dispatcher(), std::move(node_server_end), node);

  fidl::WireClient<fuchsia_driver_framework::Node> node_client(std::move(node_client_end),
                                                               dispatcher());

  auto endpoints = fidl::Endpoints<fuchsia_driver_framework::ResourceController>::Create();

  fidl::Arena arena;
  fuchsia_component_decl::OfferService service_decl;
  service_decl.source_name("service");
  service_decl.target_name("service");
  service_decl.renamed_instances(std::vector<::fuchsia_component_decl::NameMapping>{
      fuchsia_component_decl::NameMapping("default", "default")});
  service_decl.source_instance_filter(std::vector<std::string>{"default"});

  fuchsia_driver_framework::Offer natural_offer =
      fuchsia_driver_framework::Offer::WithZirconTransport(
          fuchsia_component_decl::Offer::WithService(service_decl));
  auto offers = fidl::ToWire(arena, std::vector{natural_offer});

  auto resource_args =
      fuchsia_driver_framework::wire::ResourceArgs::Builder(arena)
          .name("test-resource")
          .properties(fidl::VectorView<fuchsia_driver_framework::wire::NodeProperty2>())
          .offers(offers)
          .Build();

  bool called = false;
  node_client->ProvideResource(resource_args, std::move(endpoints.server))
      .Then([&called](auto& result) {
        ASSERT_TRUE(result.ok());
        ASSERT_FALSE(result->is_error());
        called = true;
      });
  RunLoopUntilIdle();
  ASSERT_TRUE(called);

  ASSERT_EQ(node->provided_resources().size(), 1u);
  EXPECT_EQ(node->provided_resources()[0]->name(), "test-resource");
  EXPECT_FALSE(node->provided_resources()[0]->is_self_resource());
  ASSERT_EQ(node->provided_resources()[0]->offers().size(), 1u);
  EXPECT_EQ(node->provided_resources()[0]->offers()[0].service_name, "service");
  ASSERT_EQ(node->provided_resources()[0]->properties().size(), 1u);
  EXPECT_EQ(node->provided_resources()[0]->properties()[0].key(), "fuchsia.Service");
  EXPECT_EQ(node->provided_resources()[0]->properties()[0].value().string_value().value(),
            "service");

  auto owner = node->provided_resources()[0]->owner().lock();
  ASSERT_NE(owner, nullptr);
  EXPECT_EQ(owner, node);

  endpoints.client.reset();
  RunLoopUntilIdle();

  ASSERT_EQ(node->provided_resources().size(), 0u);

  binding.Unbind();
  RunLoopUntilIdle();
}

TEST_F(Dfv2NodeTest, ProvideResourceInvalidArgs) {
  auto node = CreateNode("test-node");

  auto [node_client_end, node_server_end] =
      fidl::Endpoints<fuchsia_driver_framework::Node>::Create();
  auto binding = fidl::BindServer(dispatcher(), std::move(node_server_end), node);

  fidl::WireClient<fuchsia_driver_framework::Node> node_client(std::move(node_client_end),
                                                               dispatcher());

  auto endpoints = fidl::Endpoints<fuchsia_driver_framework::ResourceController>::Create();

  fidl::Arena arena;
  // Missing properties and offers.
  auto resource_args =
      fuchsia_driver_framework::wire::ResourceArgs::Builder(arena).name("test-resource").Build();

  bool called = false;
  node_client->ProvideResource(resource_args, std::move(endpoints.server))
      .Then([&called](auto& result) {
        ASSERT_TRUE(result.ok());
        ASSERT_TRUE(result->is_error());
        EXPECT_EQ(result->error_value(), fuchsia_driver_framework::NodeError::kUnsupportedArgs);
        called = true;
      });
  RunLoopUntilIdle();
  ASSERT_TRUE(called);

  ASSERT_EQ(node->provided_resources().size(), 0u);

  binding.Unbind();
  RunLoopUntilIdle();
}
TEST_F(Dfv2NodeTest, ProvideResourceInvalidOffer) {
  auto node = CreateNode("test-node");

  auto [node_client_end, node_server_end] =
      fidl::Endpoints<fuchsia_driver_framework::Node>::Create();
  auto binding = fidl::BindServer(dispatcher(), std::move(node_server_end), node);

  fidl::WireClient<fuchsia_driver_framework::Node> node_client(std::move(node_client_end),
                                                               dispatcher());

  auto endpoints = fidl::Endpoints<fuchsia_driver_framework::ResourceController>::Create();

  fidl::Arena arena;
  fuchsia_component_decl::OfferService service_decl;
  // Missing source_name will fail offer validation.
  fuchsia_driver_framework::Offer natural_offer =
      fuchsia_driver_framework::Offer::WithZirconTransport(
          fuchsia_component_decl::Offer::WithService(service_decl));
  auto offers = fidl::ToWire(arena, std::vector{natural_offer});

  auto resource_args =
      fuchsia_driver_framework::wire::ResourceArgs::Builder(arena)
          .name("test-resource")
          .properties(fidl::VectorView<fuchsia_driver_framework::wire::NodeProperty2>())
          .offers(offers)
          .Build();

  bool called = false;
  node_client->ProvideResource(resource_args, std::move(endpoints.server))
      .Then([&called](auto& result) {
        ASSERT_TRUE(result.ok());
        ASSERT_TRUE(result->is_error());
        EXPECT_EQ(result->error_value(),
                  fuchsia_driver_framework::NodeError::kOfferSourceNameMissing);
        called = true;
      });
  RunLoopUntilIdle();
  ASSERT_TRUE(called);

  ASSERT_EQ(node->provided_resources().size(), 0u);

  binding.Unbind();
  RunLoopUntilIdle();
}

TEST_F(Dfv2NodeTest, CompositeNodeResourceDependents) {
  const char* kParent1Name = "parent-1";
  const std::vector<fuchsia_driver_framework::NodeProperty2> kParent1NodeProperties{
      fdf::MakeProperty2("test-key-1", 2u)};
  const char* kParent2Name = "parent-2";
  const std::vector<fuchsia_driver_framework::NodeProperty2> kParent2NodeProperties{
      fdf::MakeProperty2("test-key-2", "test=value")};
  auto parent_1 = CreateNode(kParent1Name);
  parent_1->InitializeSelfResource(kParent1NodeProperties);
  auto parent_1_self = parent_1->GetSelfResource();
  ASSERT_TRUE(parent_1_self.has_value());

  auto parent_2 = CreateNode(kParent2Name);
  parent_2->InitializeSelfResource(kParent2NodeProperties);
  auto parent_2_self = parent_2->GetSelfResource();
  ASSERT_TRUE(parent_2_self.has_value());

  std::vector<fuchsia_driver_framework::NodePropertyEntry2> parent_properties;
  parent_properties.emplace_back(kParent1Name, kParent1NodeProperties);
  parent_properties.emplace_back(kParent2Name, kParent2NodeProperties);

  auto parent_1_resource = parent_1_self.value();
  auto parent_2_resource = parent_2_self.value();

  // Initially, before composite is created, they should have no dependents.
  EXPECT_TRUE(parent_1_resource->dependents().empty());
  EXPECT_TRUE(parent_2_resource->dependents().empty());

  // Create composite.
  auto composite = CreateCompositeNode("composite", {parent_1, parent_2}, parent_properties,
                                       /* primary_index */ 0);

  // Now, both parent resources should have the composite node as a dependent.
  ASSERT_EQ(parent_1_resource->dependents().size(), 1u);
  EXPECT_EQ(parent_1_resource->dependents()[0].lock(), composite);

  ASSERT_EQ(parent_2_resource->dependents().size(), 1u);
  EXPECT_EQ(parent_2_resource->dependents()[0].lock(), composite);

  // Reset our shared_ptr to composite.
  composite.reset();

  // Bind the parent_1_resource to a controller so we can remove it.
  auto [resource_client_end, resource_server_end] =
      fidl::Endpoints<fuchsia_driver_framework::ResourceController>::Create();
  parent_1_resource->Bind(std::move(resource_server_end));
  fidl::WireClient<fuchsia_driver_framework::ResourceController> resource_client(
      std::move(resource_client_end), dispatcher());

  // Remove the resource.
  auto result = resource_client->Remove();
  ASSERT_TRUE(result.ok());
  RunLoopUntilIdle();

  // The composite node should now be destroyed, and it should have removed itself from the
  // resources' dependents list.
  EXPECT_TRUE(parent_1_resource->dependents().empty());
  EXPECT_TRUE(parent_2_resource->dependents().empty());
}

// Verify that if a node is freed before the asynchronous dictionary preparation completes
// (non-composite path), it fails gracefully and does not cause a use-after-free.
TEST_F(Dfv2NodeTest, PrepDictNonCompFreeBeforeCopyReply) {
  bool destroyed = false;
  std::shared_ptr<driver_manager::Node> node(
      new driver_manager::Node("N", root(), GetNodeManager(), dispatcher()),
      [&destroyed](driver_manager::Node* n) {
        delete n;
        destroyed = true;
      });
  node->AddToDevfsForTesting(root_devnode());
  node->devfs_device().publish();
  std::weak_ptr<driver_manager::Node> weak_node = node;

  // Prevent the copy callback that references `node` from being invoked immediately.
  auto& fake_util = static_cast<FakeDictionaryUtil&>(node_manager->dictionary_util());
  fake_util.defer_copy_ = true;

  // Set the subtree dictionary to trigger CopyDictionary which will invoke the copy callback that
  // references `node`.
  node->set_collection(driver_manager::Collection::kNone);
  {
    zx::eventpair ep1, ep2;
    ASSERT_EQ(ZX_OK, zx::eventpair::create(0, &ep1, &ep2));
    node->SetSubtreeDictionaryRef(std::move(ep1));
  }

  // Prepare the dictionary, resulting in a copy callback being created.
  bool result_seen = false;
  node->PrepareDictionary([&](zx::result<> result) { result_seen = true; });
  RunLoopUntilIdle();

  // Verify that the preparation has not completed because we deferred invoking the copy callback.
  ASSERT_FALSE(result_seen);
  ASSERT_TRUE(static_cast<bool>(fake_util.pending_copy_));

  // Free the node before the copy callback is called.
  node.reset();
  RunLoopUntilIdle();
  ASSERT_TRUE(weak_node.expired());
  ASSERT_TRUE(destroyed);

  // Call the copy callback. This will panic if it tries to reference the freed `node`.
  auto cb = std::move(fake_util.pending_copy_);
  cb(zx::error(ZX_ERR_INTERNAL));
  RunLoopUntilIdle();
}

// Verify that if a composite node is freed before the asynchronous dictionary preparation
// completes (composite path, CreateDictionaryWith deferred), it fails gracefully.
TEST_F(Dfv2NodeTest, PrepDictCompFreeBeforeCreateDictReply) {
  auto node = CreateNode("test");
  StartTestDriver(node);
  ASSERT_TRUE(node->HasDriverComponent());
  ASSERT_EQ(driver_manager::NodeState::kRunning, node->GetNodeState());

  // Add parent nodes.

  // Parent 1
  auto [controller1, server1] = fidl::Endpoints<fuchsia_driver_framework::NodeController>::Create();
  auto [node1, node_server1] = fidl::Endpoints<fuchsia_driver_framework::Node>::Create();

  fuchsia_driver_framework::NodeAddArgs args_p1;
  args_p1.name("parent_1");

  fuchsia_component_decl::OfferService service_decl_1;
  service_decl_1.source_name("service_1");
  service_decl_1.target_name("service_1");
  service_decl_1.renamed_instances(std::vector<::fuchsia_component_decl::NameMapping>{
      fuchsia_component_decl::NameMapping("default", "default")});
  service_decl_1.source_instance_filter(std::vector<std::string>{"default"});

  fuchsia_driver_framework::Offer offer_1_fidl =
      fuchsia_driver_framework::Offer::WithDictionaryOffer(
          fuchsia_component_decl::Offer::WithService(service_decl_1));

  args_p1.offers2(std::vector{std::move(offer_1_fidl)});
  {
    zx::eventpair ep1, ep2;
    ASSERT_EQ(ZX_OK, zx::eventpair::create(0, &ep1, &ep2));
    args_p1.offers_dictionary(std::move(ep1));
  }

  std::shared_ptr<driver_manager::Node> parent_node_1;
  node->AddChild(
      std::move(args_p1), std::move(server1), std::move(node_server1),
      [&](fit::result<fuchsia_driver_framework::NodeError, std::shared_ptr<driver_manager::Node>>
              result) {
        ASSERT_TRUE(result.is_ok());
        parent_node_1 = result.value();
      });

  RunLoopUntilIdle();

  // Parent 2
  auto [controller2, server2] = fidl::Endpoints<fuchsia_driver_framework::NodeController>::Create();
  auto [node2, node_server2] = fidl::Endpoints<fuchsia_driver_framework::Node>::Create();

  fuchsia_driver_framework::NodeAddArgs args_p2;
  args_p2.name("parent_2");

  fuchsia_component_decl::OfferService service_decl_2;
  service_decl_2.source_name("service_2");
  service_decl_2.target_name("service_2");
  service_decl_2.renamed_instances(std::vector<::fuchsia_component_decl::NameMapping>{
      fuchsia_component_decl::NameMapping("default", "default")});
  service_decl_2.source_instance_filter(std::vector<std::string>{"default"});

  fuchsia_driver_framework::Offer offer_2_fidl =
      fuchsia_driver_framework::Offer::WithDictionaryOffer(
          fuchsia_component_decl::Offer::WithService(service_decl_2));

  args_p2.offers2(std::vector{std::move(offer_2_fidl)});
  {
    zx::eventpair ep1, ep2;
    ASSERT_EQ(ZX_OK, zx::eventpair::create(0, &ep1, &ep2));
    args_p2.offers_dictionary(std::move(ep1));
  }

  std::shared_ptr<driver_manager::Node> parent_node_2;
  node->AddChild(
      std::move(args_p2), std::move(server2), std::move(node_server2),
      [&](fit::result<fuchsia_driver_framework::NodeError, std::shared_ptr<driver_manager::Node>>
              result) {
        ASSERT_TRUE(result.is_ok());
        parent_node_2 = result.value();
      });

  RunLoopUntilIdle();

  ASSERT_TRUE(parent_node_1);
  ASSERT_TRUE(parent_node_2);

  std::shared_ptr<driver_manager::Node> composite =
      CreateCompositeNode("composite", {parent_node_1, parent_node_2}, {{}, {}});
  std::weak_ptr<driver_manager::Node> weak_composite = composite;

  // Prevent the create-dictionary callback that references `composite` from being invoked
  // immediately.
  auto& fake_util = static_cast<FakeDictionaryUtil&>(node_manager->dictionary_util());
  fake_util.defer_create_dictionary_ = true;

  // Prepare the dictionary for the composite node, resulting in a create-dictionary callback being
  // created.
  bool result_seen = false;
  composite->PrepareDictionary([&](zx::result<> result) { result_seen = true; });
  RunLoopUntilIdle();

  // Verify that the preparation has not completed because we deferred invoking the
  // create-dictionary callback.
  ASSERT_FALSE(result_seen);
  ASSERT_TRUE(static_cast<bool>(fake_util.pending_create_dictionary_));

  // Free the composite.
  composite->Remove(driver_manager::RemovalSet::kAll, nullptr);
  composite.reset();
  RunLoopUntilIdle();
  ASSERT_TRUE(weak_composite.expired());

  // Invoke the create-dictionary callback. This will panic if it tries to reference the freed
  // `composite`.
  auto cb = std::move(fake_util.pending_create_dictionary_);
  cb(zx::error(ZX_ERR_INTERNAL));
  RunLoopUntilIdle();
}

TEST_F(Dfv2NodeTest, RunHealthCheckUnboundAndBound) {
  auto node = CreateNode("test-hc");

  // 1. Unbound node returns kInvalidState.
  auto unbound_req = fuchsia_driver_framework::HealthCheckRequest::kFast;
  bool unbound_called = false;
  node->RunHealthCheck(unbound_req, [&unbound_called](auto result) {
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(fuchsia_driver_framework::HealthCheckError::kInvalidState, result.error_value());
    unbound_called = true;
  });
  EXPECT_TRUE(unbound_called);

  // 2. Start driver and bind FakeDriver to handle HealthCheck RPCs.
  StartTestDriver(node);
  auto [driver_server_end, node_client_end] = node_manager->driver_host().TakeDriver("test-hc");
  FakeDriver fake_driver(dispatcher(), std::move(driver_server_end), std::move(node_client_end));
  fake_driver.SetHealthCheckCallback(
      [](const fuchsia_driver_framework::HealthCheckRequest& req)
          -> fit::result<fuchsia_driver_framework::HealthCheckError,
                         fuchsia_driver_framework::HealthCheckResponse> {
        if (req == fuchsia_driver_framework::HealthCheckRequest::kDeep) {
          return fit::error(fuchsia_driver_framework::HealthCheckError::kNotSupported);
        }
        return fit::ok(fuchsia_driver_framework::HealthCheckResponse{{
            .conditions = {{{{
                .status = fuchsia_driver_framework::HealthStatus::kDegraded,
                .reason_code = "NODE_TEST_WARN",
            }}}},
        }});
      });

  bool fast_called = false;
  node->RunHealthCheck(unbound_req, [&fast_called](auto result) {
    ASSERT_TRUE(result.is_ok());
    ASSERT_EQ(1u, result.value().conditions()->size());
    EXPECT_EQ(fuchsia_driver_framework::HealthStatus::kDegraded,
              result.value().conditions()->at(0).status());
    EXPECT_EQ("NODE_TEST_WARN", result.value().conditions()->at(0).reason_code());
    fast_called = true;
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(fast_called);

  auto deep_req = fuchsia_driver_framework::HealthCheckRequest::kDeep;
  bool deep_called = false;
  node->RunHealthCheck(deep_req, [&deep_called](auto result) {
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(fuchsia_driver_framework::HealthCheckError::kNotSupported, result.error_value());
    deep_called = true;
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(deep_called);
}

TEST_F(Dfv2NodeTest, RunHealthCheckCachesRecordAndTimeout) {
  auto node = CreateNode("test-hc-cache");
  EXPECT_FALSE(node->last_health_check().has_value());

  StartTestDriver(node);
  auto [driver_server_end, node_client_end] =
      node_manager->driver_host().TakeDriver("test-hc-cache");
  FakeDriver fake_driver(dispatcher(), std::move(driver_server_end), std::move(node_client_end));
  fake_driver.SetHealthCheckCallback(
      [](const fuchsia_driver_framework::HealthCheckRequest& req)
          -> fit::result<fuchsia_driver_framework::HealthCheckError,
                         fuchsia_driver_framework::HealthCheckResponse> {
        if (req == fuchsia_driver_framework::HealthCheckRequest::kPing) {
          return fit::error(fuchsia_driver_framework::HealthCheckError::kTimeout);
        }
        if (req == fuchsia_driver_framework::HealthCheckRequest::kDeep) {
          return fit::error(fuchsia_driver_framework::HealthCheckError::kNotSupported);
        }
        return fit::ok(fuchsia_driver_framework::HealthCheckResponse{{
            .diagnostics = std::vector<fuchsia_driver_framework::HealthDiagnosticItem>{
                {{.key = "str_k",
                  .value =
                      fuchsia_driver_framework::HealthDiagnosticValue::WithStringValue("val")}},
                {{.key = "int_k",
                  .value = fuchsia_driver_framework::HealthDiagnosticValue::WithIntValue(-3)}},
                {{.key = "uint_k",
                  .value = fuchsia_driver_framework::HealthDiagnosticValue::WithUintValue(7u)}},
                {{.key = "bool_k",
                  .value = fuchsia_driver_framework::HealthDiagnosticValue::WithBoolValue(true)}},
                {{.key = "ts_k",
                  .value = fuchsia_driver_framework::HealthDiagnosticValue::WithTimestamp(
                      zx::time_boot(1234))}},
            },
            .conditions = std::vector<fuchsia_driver_framework::HealthCondition>{
                {{
                    .status = fuchsia_driver_framework::HealthStatus::kDegraded,
                    .reason_code = "CACHE_WARN",
                    .message = "Cached warning",
                    .first_observed = zx::time_boot(10),
                    .last_observed = zx::time_boot(20),
                    .occurrence_count = 2,
                }},
                {{
                    .status = fuchsia_driver_framework::HealthStatus::kOk,
                    .reason_code = "CACHE_INFO",
                }},
            },
        }});
      });

  auto fast_req = fuchsia_driver_framework::HealthCheckRequest::kFast;
  bool fast_done = false;
  node->RunHealthCheck(fast_req, [&fast_done](auto result) {
    ASSERT_TRUE(result.is_ok());
    fast_done = true;
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(fast_done);

  ASSERT_TRUE(node->last_health_check().has_value());
  const auto& rec = node->last_health_check().value();
  EXPECT_EQ(fuchsia_driver_framework::HealthStatus::kDegraded, rec.status);
  EXPECT_FALSE(rec.error.has_value());
  EXPECT_EQ(Now(), rec.timestamp);
  ASSERT_EQ(5u, rec.diagnostics.size());
  EXPECT_EQ("str_k", rec.diagnostics[0].key());
  EXPECT_EQ("val", rec.diagnostics[0].value().string_value().value());
  EXPECT_EQ(-3, rec.diagnostics[1].value().int_value().value());
  EXPECT_EQ(7u, rec.diagnostics[2].value().uint_value().value());
  EXPECT_EQ(true, rec.diagnostics[3].value().bool_value().value());
  EXPECT_EQ(1234, rec.diagnostics[4].value().timestamp().value().get());
  // Both conditions are cached verbatim.
  ASSERT_EQ(2u, rec.conditions.size());
  EXPECT_EQ("CACHE_WARN", rec.conditions[0].reason_code());
  EXPECT_EQ(fuchsia_driver_framework::HealthStatus::kDegraded, rec.conditions[0].status());
  EXPECT_EQ("Cached warning", rec.conditions[0].message());
  EXPECT_EQ(10, rec.conditions[0].first_observed().value().get());
  EXPECT_EQ(20, rec.conditions[0].last_observed().value().get());
  EXPECT_EQ(2u, rec.conditions[0].occurrence_count());
  EXPECT_EQ("CACHE_INFO", rec.conditions[1].reason_code());
  EXPECT_EQ(fuchsia_driver_framework::HealthStatus::kOk, rec.conditions[1].status());

  // A timeout error is cached with a synthetic DISPATCHER_TIMEOUT condition.
  auto ping_req = fuchsia_driver_framework::HealthCheckRequest::kPing;
  bool ping_done = false;
  node->RunHealthCheck(ping_req, [&ping_done](auto result) {
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(fuchsia_driver_framework::HealthCheckError::kTimeout, result.error_value());
    ping_done = true;
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(ping_done);

  ASSERT_TRUE(node->last_health_check().has_value());
  EXPECT_FALSE(node->last_health_check()->status.has_value());
  EXPECT_EQ(fuchsia_driver_framework::HealthCheckError::kTimeout, node->last_health_check()->error);
  ASSERT_EQ(1u, node->last_health_check()->conditions.size());
  EXPECT_EQ("DISPATCHER_TIMEOUT", node->last_health_check()->conditions[0].reason_code());
  EXPECT_EQ(fuchsia_driver_framework::HealthStatus::kUnhealthy,
            node->last_health_check()->conditions[0].status());
  EXPECT_EQ("Driver dispatcher timed out responding to HealthCheck",
            node->last_health_check()->conditions[0].message());
  EXPECT_TRUE(node->last_health_check()->diagnostics.empty());

  // A NotSupported error (e.g. from legacy DFv1 compat drivers) carries no information about the
  // driver's health, so it does not replace the informative TIMEOUT record.
  auto deep_req = fuchsia_driver_framework::HealthCheckRequest::kDeep;
  bool deep_done = false;
  node->RunHealthCheck(deep_req, [&deep_done](auto result) {
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(fuchsia_driver_framework::HealthCheckError::kNotSupported, result.error_value());
    deep_done = true;
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(deep_done);

  ASSERT_TRUE(node->last_health_check().has_value());
  EXPECT_EQ(fuchsia_driver_framework::HealthCheckError::kTimeout, node->last_health_check()->error);
  EXPECT_EQ(fuchsia_driver_framework::HealthCheckRequest::kPing, node->last_health_check()->level);
  EXPECT_EQ("DISPATCHER_TIMEOUT", node->last_health_check()->conditions[0].reason_code());

  // A DEGRADED FAST result replaces the TIMEOUT, and an OK PING afterwards does not clear it: a
  // liveness ping says nothing about the hardware.
  fast_done = false;
  node->RunHealthCheck(fast_req, [&fast_done](auto result) {
    ASSERT_TRUE(result.is_ok());
    fast_done = true;
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(fast_done);
  ASSERT_TRUE(node->last_health_check().has_value());
  EXPECT_EQ(fuchsia_driver_framework::HealthStatus::kDegraded, node->last_health_check()->status);
  EXPECT_EQ(fuchsia_driver_framework::HealthCheckRequest::kFast, node->last_health_check()->level);

  fake_driver.SetHealthCheckCallback(
      [](const fuchsia_driver_framework::HealthCheckRequest& req)
          -> fit::result<fuchsia_driver_framework::HealthCheckError,
                         fuchsia_driver_framework::HealthCheckResponse> {
        return fit::ok(fuchsia_driver_framework::HealthCheckResponse{});
      });
  ping_done = false;
  node->RunHealthCheck(ping_req, [&ping_done](auto result) {
    ASSERT_TRUE(result.is_ok());
    ping_done = true;
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(ping_done);
  ASSERT_TRUE(node->last_health_check().has_value());
  EXPECT_EQ(fuchsia_driver_framework::HealthStatus::kDegraded, node->last_health_check()->status);
  EXPECT_EQ(fuchsia_driver_framework::HealthCheckRequest::kFast, node->last_health_check()->level);
  EXPECT_EQ("CACHE_WARN", node->last_health_check()->conditions[0].reason_code());

  // Starting a new driver component on the node resets its cached health check record.
  node_manager->RemoveController("test-hc-cache");
  RunLoopUntilIdle();
  StartTestDriver(node);
  EXPECT_FALSE(node->last_health_check().has_value());
}

TEST_F(Dfv2NodeTest, RunHealthCheckDriverHostCrashWhileInFlight) {
  auto node = CreateNode("test-hc-crash");
  StartTestDriver(node);
  auto [driver_server_end, node_client_end] =
      node_manager->driver_host().TakeDriver("test-hc-crash");
  FakeDriver fake_driver(dispatcher(), std::move(driver_server_end), std::move(node_client_end));
  // The driver host crashes (error epitaph) with the check in flight.
  fake_driver.SetCloseOnHealthCheck(ZX_ERR_INTERNAL);

  bool done = false;
  node->RunHealthCheck(fuchsia_driver_framework::HealthCheckRequest::kFast, [&done](auto result) {
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(fuchsia_driver_framework::HealthCheckError::kInternalError, result.error_value());
    done = true;
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(done);

  ASSERT_TRUE(node->last_health_check().has_value());
  EXPECT_EQ(fuchsia_driver_framework::HealthStatus::kUnhealthy, node->last_health_check()->status);
  EXPECT_EQ(fuchsia_driver_framework::HealthCheckRequest::kFast, node->last_health_check()->level);
  EXPECT_EQ("DRIVER_HOST_PEER_CLOSED", node->last_health_check()->conditions[0].reason_code());
}

TEST_F(Dfv2NodeTest, HealthCheckBackstopDeadlineMirrorsDriverHost) {
  using driver_manager::Node;
  // The backstop is the driver host's per-level deadline (250ms / 2s / 2min) plus slack, so a
  // check that the host times out itself normally reports the host's TIMEOUT, not the backstop.
  EXPECT_EQ(zx::msec(250) + Node::kHealthCheckBackstopSlack,
            Node::HealthCheckBackstopDeadline(fuchsia_driver_framework::HealthCheckRequest::kPing));
  EXPECT_EQ(zx::sec(2) + Node::kHealthCheckBackstopSlack,
            Node::HealthCheckBackstopDeadline(fuchsia_driver_framework::HealthCheckRequest::kFast));
  EXPECT_EQ(zx::sec(120) + Node::kHealthCheckBackstopSlack,
            Node::HealthCheckBackstopDeadline(fuchsia_driver_framework::HealthCheckRequest::kDeep));
}

TEST_F(Dfv2NodeTest, RunHealthCheckBackstopTimesOutWedgedDriverHost) {
  using driver_manager::Node;
  auto node = CreateNode("test-hc-wedged");
  StartTestDriver(node);
  auto [driver_server_end, node_client_end] =
      node_manager->driver_host().TakeDriver("test-hc-wedged");
  FakeDriver fake_driver(dispatcher(), std::move(driver_server_end), std::move(node_client_end));
  // The driver host process is wedged: it receives the request but never answers it.
  fake_driver.SetHangOnHealthCheck(true);

  auto fast_req = fuchsia_driver_framework::HealthCheckRequest::kFast;
  int calls = 0;
  std::optional<fit::result<fuchsia_driver_framework::HealthCheckError,
                            fuchsia_driver_framework::HealthCheckResponse>>
      outcome;
  node->RunHealthCheck(fast_req, [&calls, &outcome](auto result) {
    ++calls;
    outcome = std::move(result);
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(fake_driver.has_pending_health_check());
  EXPECT_EQ(0, calls);
  EXPECT_FALSE(node->last_health_check().has_value());

  // Nothing happens until the backstop deadline for the level has elapsed.
  RunLoopFor(Node::HealthCheckBackstopDeadline(fast_req) - zx::msec(1));
  EXPECT_EQ(0, calls);
  EXPECT_FALSE(node->last_health_check().has_value());

  RunLoopFor(zx::msec(1));
  ASSERT_EQ(1, calls);
  ASSERT_TRUE(outcome->is_error());
  EXPECT_EQ(fuchsia_driver_framework::HealthCheckError::kTimeout, outcome->error_value());

  // The timeout is cached like any other failure, with a synthetic condition naming the host.
  ASSERT_TRUE(node->last_health_check().has_value());
  const auto& rec = node->last_health_check().value();
  EXPECT_FALSE(rec.status.has_value());
  EXPECT_EQ(fuchsia_driver_framework::HealthCheckError::kTimeout, rec.error);
  EXPECT_EQ(fast_req, rec.level);
  EXPECT_EQ(Now(), rec.timestamp);
  ASSERT_EQ(1u, rec.conditions.size());
  EXPECT_EQ("DRIVER_HOST_TIMEOUT", rec.conditions[0].reason_code());
  EXPECT_EQ(fuchsia_driver_framework::HealthStatus::kUnhealthy, rec.conditions[0].status());

  // The host wakes up and answers the stale request. The reply is dropped: the callback is not
  // invoked a second time and the cached TIMEOUT record stands.
  fake_driver.ReplyToPendingHealthCheck(fit::ok(fuchsia_driver_framework::HealthCheckResponse{{
      .conditions = {{{{
          .status = fuchsia_driver_framework::HealthStatus::kDegraded,
          .reason_code = "LATE_REPLY",
      }}}},
  }}));
  RunLoopUntilIdle();
  EXPECT_EQ(1, calls);
  ASSERT_TRUE(node->last_health_check().has_value());
  EXPECT_EQ(fuchsia_driver_framework::HealthCheckError::kTimeout, node->last_health_check()->error);
  EXPECT_EQ("DRIVER_HOST_TIMEOUT", node->last_health_check()->conditions[0].reason_code());

  // A check the host answers in time completes with the host's result, and the backstop that was
  // armed for it is a no-op when it later fires.
  fake_driver.SetHangOnHealthCheck(false);
  int ping_calls = 0;
  node->RunHealthCheck(fuchsia_driver_framework::HealthCheckRequest::kPing,
                       [&ping_calls](auto result) {
                         ++ping_calls;
                         EXPECT_TRUE(result.is_ok());
                       });
  RunLoopUntilIdle();
  EXPECT_EQ(1, ping_calls);
  // The status-less DRIVER_HOST_TIMEOUT record is not retained as the hardware baseline, so the
  // recovered OK PING is published as-is.
  ASSERT_TRUE(node->last_health_check().has_value());
  EXPECT_FALSE(node->last_health_check()->error.has_value());
  EXPECT_EQ(fuchsia_driver_framework::HealthStatus::kOk, node->last_health_check()->status);
  EXPECT_EQ(fuchsia_driver_framework::HealthCheckRequest::kPing, node->last_health_check()->level);
  RunLoopFor(
      Node::HealthCheckBackstopDeadline(fuchsia_driver_framework::HealthCheckRequest::kDeep));
  EXPECT_EQ(1, ping_calls);
  EXPECT_EQ(1, calls);
}

TEST_F(Dfv2NodeTest, RunHealthCheckBackstopIsNoOpAfterDriverHostCrash) {
  using driver_manager::Node;
  auto node = CreateNode("test-hc-wedged-crash");
  StartTestDriver(node);
  auto [driver_server_end, node_client_end] =
      node_manager->driver_host().TakeDriver("test-hc-wedged-crash");
  auto fake_driver = std::make_unique<FakeDriver>(dispatcher(), std::move(driver_server_end),
                                                  std::move(node_client_end));
  fake_driver->SetHangOnHealthCheck(true);

  auto ping_req = fuchsia_driver_framework::HealthCheckRequest::kPing;
  int calls = 0;
  node->RunHealthCheck(ping_req, [&calls](auto result) {
    ++calls;
    ASSERT_TRUE(result.is_error());
    EXPECT_EQ(fuchsia_driver_framework::HealthCheckError::kInternalError, result.error_value());
  });
  RunLoopUntilIdle();
  EXPECT_EQ(0, calls);

  // The wedged host dies before the backstop fires: the channel closure completes the check, and
  // the backstop that fires afterwards must neither complete it again nor overwrite the record.
  fake_driver.reset();
  RunLoopUntilIdle();
  EXPECT_EQ(1, calls);
  ASSERT_TRUE(node->last_health_check().has_value());
  EXPECT_EQ("DRIVER_HOST_PEER_CLOSED", node->last_health_check()->conditions[0].reason_code());

  RunLoopFor(Node::HealthCheckBackstopDeadline(ping_req));
  EXPECT_EQ(1, calls);
  EXPECT_EQ("DRIVER_HOST_PEER_CLOSED", node->last_health_check()->conditions[0].reason_code());
}

TEST_F(Dfv2NodeTest, RunHealthCheckBackstopWhileShuttingDownReturnsInvalidState) {
  using driver_manager::Node;
  auto node = CreateNode("test-hc-wedged-stopping");
  StartTestDriver(node);
  auto [driver_server_end, node_client_end] =
      node_manager->driver_host().TakeDriver("test-hc-wedged-stopping");
  FakeDriver fake_driver(dispatcher(), std::move(driver_server_end), std::move(node_client_end));
  fake_driver.SetHangOnHealthCheck(true);

  auto ping_req = fuchsia_driver_framework::HealthCheckRequest::kPing;
  int calls = 0;
  std::optional<fit::result<fuchsia_driver_framework::HealthCheckError,
                            fuchsia_driver_framework::HealthCheckResponse>>
      outcome;
  node->RunHealthCheck(ping_req, [&calls, &outcome](auto result) {
    ++calls;
    outcome = std::move(result);
  });
  RunLoopUntilIdle();
  EXPECT_EQ(0, calls);

  // Begin removing the node while the driver host is wedged (so Stop() does not close the channel
  // immediately). When the backstop fires on a node that is no longer running, it completes with
  // kInvalidState and does not cache a spurious DRIVER_HOST_TIMEOUT record.
  node->Remove(driver_manager::RemovalSet::kAll, nullptr);
  RunLoopUntilIdle();
  ASSERT_FALSE(node->is_running());

  RunLoopFor(Node::HealthCheckBackstopDeadline(ping_req));
  ASSERT_EQ(1, calls);
  ASSERT_TRUE(outcome->is_error());
  EXPECT_EQ(fuchsia_driver_framework::HealthCheckError::kInvalidState, outcome->error_value());
  EXPECT_FALSE(node->last_health_check().has_value());
}

// A clean ZX_OK close while a check is in flight is deliberately not tested: the C++ FIDL client
// cannot represent a two-way call cut short by a ZX_OK epitaph (IncomingHeaderAndMessage asserts
// on a ZX_OK failure status in debug builds), which is why driver-host answers every in-flight
// check with INVALID_STATE before it closes the channel. The branch in Node::RunHealthCheck that
// skips caching for a clean close is only a defensive fallback.

TEST_F(Dfv2NodeTest, RunHealthCheckPingFailureDoesNotLaunderHardwareFault) {
  auto node = CreateNode("test-hc-launder");
  StartTestDriver(node);
  auto [driver_server_end, node_client_end] =
      node_manager->driver_host().TakeDriver("test-hc-launder");
  FakeDriver fake_driver(dispatcher(), std::move(driver_server_end), std::move(node_client_end));

  // FAST reports a hardware fault; PING is driven by |ping_result| below.
  fit::result<fuchsia_driver_framework::HealthCheckError,
              fuchsia_driver_framework::HealthCheckResponse>
      ping_result = fit::error(fuchsia_driver_framework::HealthCheckError::kTimeout);
  fake_driver.SetHealthCheckCallback(
      [&ping_result](const fuchsia_driver_framework::HealthCheckRequest& req)
          -> fit::result<fuchsia_driver_framework::HealthCheckError,
                         fuchsia_driver_framework::HealthCheckResponse> {
        if (req == fuchsia_driver_framework::HealthCheckRequest::kPing) {
          return ping_result;
        }
        return fit::ok(fuchsia_driver_framework::HealthCheckResponse{{
            .conditions = {{{{
                .status = fuchsia_driver_framework::HealthStatus::kUnhealthy,
                .reason_code = "PHY_UNLOCKED",
            }}}},
        }});
      });

  auto run = [&](fuchsia_driver_framework::HealthCheckRequest level) {
    bool done = false;
    node->RunHealthCheck(level, [&done](auto) { done = true; });
    RunLoopUntilIdle();
    EXPECT_TRUE(done);
  };

  run(fuchsia_driver_framework::HealthCheckRequest::kFast);
  ASSERT_TRUE(node->last_health_check().has_value());
  EXPECT_EQ(fuchsia_driver_framework::HealthStatus::kUnhealthy, node->last_health_check()->status);
  const zx::time fast_timestamp = node->last_health_check()->timestamp;

  // A PING timeout is the more urgent news, so it is published...
  RunLoopFor(zx::sec(1));
  run(fuchsia_driver_framework::HealthCheckRequest::kPing);
  EXPECT_EQ(fuchsia_driver_framework::HealthCheckError::kTimeout, node->last_health_check()->error);
  EXPECT_EQ(fuchsia_driver_framework::HealthCheckRequest::kPing, node->last_health_check()->level);
  EXPECT_NE(fast_timestamp, node->last_health_check()->timestamp);

  // ...but once the dispatcher answers again, the hardware fault from the FAST check is published
  // again (with its original timestamp) rather than being replaced by the OK liveness ping.
  RunLoopFor(zx::sec(1));
  ping_result = fit::ok(fuchsia_driver_framework::HealthCheckResponse{});
  run(fuchsia_driver_framework::HealthCheckRequest::kPing);
  ASSERT_TRUE(node->last_health_check().has_value());
  EXPECT_EQ(fuchsia_driver_framework::HealthStatus::kUnhealthy, node->last_health_check()->status);
  EXPECT_EQ(fuchsia_driver_framework::HealthCheckRequest::kFast, node->last_health_check()->level);
  EXPECT_EQ(fast_timestamp, node->last_health_check()->timestamp);
  ASSERT_EQ(1u, node->last_health_check()->conditions.size());
  EXPECT_EQ("PHY_UNLOCKED", node->last_health_check()->conditions[0].reason_code());

  // A DEGRADED PING also does not hide the higher-severity UNHEALTHY FAST record.
  ping_result = fit::ok(fuchsia_driver_framework::HealthCheckResponse().conditions(
      {{fuchsia_driver_framework::HealthCondition()
            .status(fuchsia_driver_framework::HealthStatus::kDegraded)
            .reason_code("PING_DEGRADED")}}));
  run(fuchsia_driver_framework::HealthCheckRequest::kPing);
  ASSERT_TRUE(node->last_health_check().has_value());
  EXPECT_EQ(fuchsia_driver_framework::HealthStatus::kUnhealthy, node->last_health_check()->status);
  EXPECT_EQ(fuchsia_driver_framework::HealthCheckRequest::kFast, node->last_health_check()->level);
  ASSERT_EQ(1u, node->last_health_check()->conditions.size());
  EXPECT_EQ("PHY_UNLOCKED", node->last_health_check()->conditions[0].reason_code());
  ping_result = fit::ok(fuchsia_driver_framework::HealthCheckResponse{});

  // A later OK FAST check clears it, after which an OK PING is published as-is.
  fake_driver.SetHealthCheckCallback(
      [](const fuchsia_driver_framework::HealthCheckRequest& req)
          -> fit::result<fuchsia_driver_framework::HealthCheckError,
                         fuchsia_driver_framework::HealthCheckResponse> {
        return fit::ok(fuchsia_driver_framework::HealthCheckResponse{});
      });
  run(fuchsia_driver_framework::HealthCheckRequest::kFast);
  EXPECT_EQ(fuchsia_driver_framework::HealthStatus::kOk, node->last_health_check()->status);
  EXPECT_EQ(fuchsia_driver_framework::HealthCheckRequest::kFast, node->last_health_check()->level);
  run(fuchsia_driver_framework::HealthCheckRequest::kPing);
  EXPECT_EQ(fuchsia_driver_framework::HealthStatus::kOk, node->last_health_check()->status);
  EXPECT_EQ(fuchsia_driver_framework::HealthCheckRequest::kPing, node->last_health_check()->level);
}

namespace {

TEST_F(Dfv2NodeTest, RunHealthCheckFastTimeoutDoesNotPoisonSubsequentOkPing) {
  auto node = CreateNode("test-hc-fast-timeout");
  StartTestDriver(node);
  auto [driver_server_end, node_client_end] =
      node_manager->driver_host().TakeDriver("test-hc-fast-timeout");
  FakeDriver fake_driver(dispatcher(), std::move(driver_server_end), std::move(node_client_end));

  // Initially the driver dispatcher stalls on a FAST check (e.g. during a neighbor sweep).
  fake_driver.SetHealthCheckCallback(
      [](const fuchsia_driver_framework::HealthCheckRequest& req)
          -> fit::result<fuchsia_driver_framework::HealthCheckError,
                         fuchsia_driver_framework::HealthCheckResponse> {
        return fit::error(fuchsia_driver_framework::HealthCheckError::kTimeout);
      });

  auto run = [&](fuchsia_driver_framework::HealthCheckRequest level) {
    bool done = false;
    node->RunHealthCheck(level, [&done](const auto&) { done = true; });
    RunLoopUntilIdle();
    EXPECT_TRUE(done);
  };

  run(fuchsia_driver_framework::HealthCheckRequest::kFast);
  ASSERT_TRUE(node->last_health_check().has_value());
  EXPECT_EQ(fuchsia_driver_framework::HealthCheckError::kTimeout, node->last_health_check()->error);

  // Once the dispatcher unblocks and answers a liveness PING with OK, the stale FAST TIMEOUT must
  // not overwrite the recovered OK PING.
  fake_driver.SetHealthCheckCallback(
      [](const fuchsia_driver_framework::HealthCheckRequest& req)
          -> fit::result<fuchsia_driver_framework::HealthCheckError,
                         fuchsia_driver_framework::HealthCheckResponse> {
        return fit::ok(fuchsia_driver_framework::HealthCheckResponse{});
      });

  RunLoopFor(zx::sec(1));
  auto before_ping = Now();
  run(fuchsia_driver_framework::HealthCheckRequest::kPing);
  ASSERT_TRUE(node->last_health_check().has_value());
  EXPECT_EQ(fuchsia_driver_framework::HealthStatus::kOk, node->last_health_check()->status);
  EXPECT_FALSE(node->last_health_check()->error.has_value());
  EXPECT_EQ(fuchsia_driver_framework::HealthCheckRequest::kPing, node->last_health_check()->level);
  EXPECT_GE(node->last_health_check()->timestamp, before_ping);
}

TEST_F(Dfv2NodeTest, RunHealthCheckFastInternalErrorDoesNotPoisonSubsequentOkPing) {
  auto node = CreateNode("test-hc-fast-internal-error");
  StartTestDriver(node);
  auto [driver_server_end, node_client_end] =
      node_manager->driver_host().TakeDriver("test-hc-fast-internal-error");
  FakeDriver fake_driver(dispatcher(), std::move(driver_server_end), std::move(node_client_end));

  fake_driver.SetHealthCheckCallback(
      [](const fuchsia_driver_framework::HealthCheckRequest& req)
          -> fit::result<fuchsia_driver_framework::HealthCheckError,
                         fuchsia_driver_framework::HealthCheckResponse> {
        return fit::error(fuchsia_driver_framework::HealthCheckError::kInternalError);
      });

  auto run = [&](fuchsia_driver_framework::HealthCheckRequest level) {
    bool done = false;
    node->RunHealthCheck(level, [&done](const auto&) { done = true; });
    RunLoopUntilIdle();
    EXPECT_TRUE(done);
  };

  run(fuchsia_driver_framework::HealthCheckRequest::kFast);
  ASSERT_TRUE(node->last_health_check().has_value());
  EXPECT_EQ(fuchsia_driver_framework::HealthCheckError::kInternalError,
            node->last_health_check()->error);

  fake_driver.SetHealthCheckCallback(
      [](const fuchsia_driver_framework::HealthCheckRequest& req)
          -> fit::result<fuchsia_driver_framework::HealthCheckError,
                         fuchsia_driver_framework::HealthCheckResponse> {
        return fit::ok(fuchsia_driver_framework::HealthCheckResponse{});
      });

  RunLoopFor(zx::sec(1));
  auto before_ping = Now();
  run(fuchsia_driver_framework::HealthCheckRequest::kPing);
  ASSERT_TRUE(node->last_health_check().has_value());
  EXPECT_EQ(fuchsia_driver_framework::HealthStatus::kOk, node->last_health_check()->status);
  EXPECT_FALSE(node->last_health_check()->error.has_value());
  EXPECT_EQ(fuchsia_driver_framework::HealthCheckRequest::kPing, node->last_health_check()->level);
  EXPECT_GE(node->last_health_check()->timestamp, before_ping);
}

TEST_F(Dfv2NodeTest, DhcLogThrottleSuppressesFlappingTransitionsAndFiresTrailingSummary) {
  auto node = CreateNode("test-hc-throttle");
  StartTestDriver(node);
  auto [driver_server_end, node_client_end] =
      node_manager->driver_host().TakeDriver("test-hc-throttle");
  FakeDriver fake_driver(dispatcher(), std::move(driver_server_end), std::move(node_client_end));
  using NodeType = std::remove_reference_t<decltype(*node)>;

  auto flap_to = [&](bool unhealthy) {
    fuchsia_driver_framework::HealthCheckResponse response;
    if (unhealthy) {
      response.conditions({{fuchsia_driver_framework::HealthCondition()
                                .status(fuchsia_driver_framework::HealthStatus::kUnhealthy)
                                .reason_code("FLAP")}});
    }
    EXPECT_EQ(ZX_OK, fake_driver
                         .SendHealthAlert(fuchsia_driver_framework::HealthAlert::WithSelfFault(
                             std::move(response)))
                         .status_value());
    RunLoopUntilIdle();
  };

  RunLoopFor(zx::sec(100));
  for (int i = 0; i < 10; ++i) {
    flap_to(/*unhealthy=*/i % 2 == 0);
    RunLoopFor(zx::msec(1));
  }
  const uint64_t suppressed_in_window = 10u - NodeType::kMaxDhcLogsPerWindow;
  EXPECT_EQ(suppressed_in_window, node->dhc_logs_suppressed());
  EXPECT_EQ(suppressed_in_window, node->dhc_logs_suppressed_pending());

  // The trailing summary fires when the window ends and reports the pending count.
  RunLoopFor(NodeType::kDhcLogWindow);
  EXPECT_EQ(0u, node->dhc_logs_suppressed_pending());
  EXPECT_EQ(suppressed_in_window, node->dhc_logs_suppressed());

  // A subsequent transition is in a new window and starts logging again.
  flap_to(/*unhealthy=*/true);
  EXPECT_EQ(suppressed_in_window, node->dhc_logs_suppressed());
  EXPECT_EQ(0u, node->dhc_logs_suppressed_pending());

  // Suppressed lines pending when the driver restarts are flushed by the restart rather than
  // leaking onto the new driver instance's first transition.
  for (int i = 0; i < 6; ++i) {
    flap_to(/*unhealthy=*/i % 2 == 1);
    RunLoopFor(zx::msec(1));
  }
  EXPECT_GT(node->dhc_logs_suppressed_pending(), 0u);
  node->ResetHealthCheckState();
  EXPECT_EQ(0u, node->dhc_logs_suppressed_pending());
}

TEST_F(Dfv2NodeTest, GlobalDhcWarnTokenBucketCapsLogsAcrossNodes) {
  // The bucket is process-wide; start from a known state and leave the window expired so other
  // tests are unaffected by the 40 WARN attempts below. Log output itself is not observable here,
  // so this exercises the bucket's bookkeeping across many nodes without crashing.
  driver_manager::Node::ResetGlobalDhcWarnBucketForTesting();
  RunLoopFor(zx::sec(100));
  for (int i = 0; i < 40; ++i) {
    auto node = CreateNode("test-global-bucket-" + std::to_string(i));
    StartTestDriver(node);
    auto [driver_server_end, node_client_end] =
        node_manager->driver_host().TakeDriver("test-global-bucket-" + std::to_string(i));
    FakeDriver fake_driver(dispatcher(), std::move(driver_server_end), std::move(node_client_end));

    EXPECT_EQ(ZX_OK, fake_driver
                         .SendHealthAlert(fuchsia_driver_framework::HealthAlert::WithSelfFault(
                             fuchsia_driver_framework::HealthCheckResponse().conditions(
                                 {{fuchsia_driver_framework::HealthCondition()
                                       .status(fuchsia_driver_framework::HealthStatus::kUnhealthy)
                                       .reason_code("BUCKET_TEST")}})))
                         .status_value());
    RunLoopUntilIdle();
    EXPECT_EQ(1u, node->unhealthy_count());
  }
  driver_manager::Node::ResetGlobalDhcWarnBucketForTesting();
}

TEST(DhcSanitizeTest, SanitizeDhcStrings) {
  EXPECT_EQ("OK", driver_manager::Node::SanitizeDhcReason("OK"));
  EXPECT_EQ("invalid_chars", driver_manager::Node::SanitizeDhcReason("invalid\nchars"));

  EXPECT_EQ("Clean message", driver_manager::Node::SanitizeDhcMessage("Clean message"));
  EXPECT_EQ("Clean 'message'", driver_manager::Node::SanitizeDhcMessage("Clean \"message\""));
  EXPECT_EQ("Clean  message ", driver_manager::Node::SanitizeDhcMessage("Clean \nmessage\t"));

  // Truncation at 256 bytes on valid UTF-8
  std::string long_msg(300, 'A');
  EXPECT_EQ(256u, driver_manager::Node::SanitizeDhcMessage(long_msg).size());

  // Multi-byte UTF-8 character ("\xc3\xa9", 2 bytes) starting at index 255 (split across 256)
  // must drop the split character without corrupting a preceding multi-byte character at 253..254.
  std::string utf8_split = std::string(253, 'A') + "\xc3\xa9" + "\xc3\xa9" + "BC";
  EXPECT_EQ(255u, driver_manager::Node::SanitizeDhcMessage(utf8_split).size());

  // Multi-byte UTF-8 character starting cleanly at index 256 must keep all 256 preceding bytes.
  std::string utf8_boundary = std::string(254, 'A') + "\xc3\xa9" + "\xc3\xa9" + "BC";
  EXPECT_EQ(256u, driver_manager::Node::SanitizeDhcMessage(utf8_boundary).size());
}

TEST_F(Dfv2NodeTest, HealthTransitionHistoryBoundedAndTracksFlapping) {
  auto node = CreateNode("test-hc-flap");
  StartTestDriver(node);
  auto [driver_server_end, node_client_end] =
      node_manager->driver_host().TakeDriver("test-hc-flap");
  FakeDriver fake_driver(dispatcher(), std::move(driver_server_end), std::move(node_client_end));

  // Initial OK check does not record a transition entry.
  EXPECT_EQ(ZX_OK, fake_driver
                       .SendHealthAlert(fuchsia_driver_framework::HealthAlert::WithSelfFault(
                           fuchsia_driver_framework::HealthCheckResponse{}))
                       .status_value());
  RunLoopUntilIdle();
  EXPECT_EQ(0u, node->unhealthy_count());
  EXPECT_EQ(0u, node->recovered_count());
  EXPECT_TRUE(node->health_history().empty());

  // Flap between UNHEALTHY and OK 10 times (20 transitions total, exceeding
  // kMaxHealthHistoryEntries=16).
  for (size_t i = 0; i < 10; ++i) {
    EXPECT_EQ(ZX_OK, fake_driver
                         .SendHealthAlert(fuchsia_driver_framework::HealthAlert::WithSelfFault(
                             fuchsia_driver_framework::HealthCheckResponse().conditions(
                                 {{fuchsia_driver_framework::HealthCondition()
                                       .status(fuchsia_driver_framework::HealthStatus::kUnhealthy)
                                       .reason_code("FLAP_ERR_" + std::to_string(i))
                                       .message("Flap error")}})))
                         .status_value());
    RunLoopUntilIdle();

    // Duplicate identical alert does not add a redundant transition entry or bump unhealthy_count.
    EXPECT_EQ(ZX_OK, fake_driver
                         .SendHealthAlert(fuchsia_driver_framework::HealthAlert::WithSelfFault(
                             fuchsia_driver_framework::HealthCheckResponse().conditions(
                                 {{fuchsia_driver_framework::HealthCondition()
                                       .status(fuchsia_driver_framework::HealthStatus::kUnhealthy)
                                       .reason_code("FLAP_ERR_" + std::to_string(i))
                                       .message("Flap error")}})))
                         .status_value());
    RunLoopUntilIdle();

    EXPECT_EQ(ZX_OK, fake_driver
                         .SendHealthAlert(fuchsia_driver_framework::HealthAlert::WithSelfFault(
                             fuchsia_driver_framework::HealthCheckResponse{}))
                         .status_value());
    RunLoopUntilIdle();
  }

  EXPECT_EQ(10u, node->unhealthy_count());
  EXPECT_EQ(10u, node->recovered_count());
  ASSERT_EQ(driver_manager::Node::kMaxHealthHistoryEntries, node->health_history().size());
  // The ring retains the latest 16 of the 20 transitions (starting at i=2's UNHEALTHY).
  EXPECT_EQ("FLAP_ERR_2", node->health_history().front().reason_code);
  EXPECT_EQ(fuchsia_driver_framework::HealthStatus::kOk, node->health_history().back().status);
}

TEST_F(Dfv2NodeTest, OnHealthAlertSelfFaultRecordsDetailsAndCounters) {
  auto child = CreateNode("child-sf-details");
  StartTestDriver(child);
  auto [child_driver_server_end, child_node_client_end] =
      node_manager->driver_host().TakeDriver("child-sf-details");
  FakeDriver child_driver(dispatcher(), std::move(child_driver_server_end),
                          std::move(child_node_client_end));

  EXPECT_EQ(ZX_OK, child_driver
                       .SendHealthAlert(fuchsia_driver_framework::HealthAlert::WithSelfFault(
                           fuchsia_driver_framework::HealthCheckResponse().conditions(
                               {{fuchsia_driver_framework::HealthCondition()
                                     .status(fuchsia_driver_framework::HealthStatus::kUnhealthy)
                                     .reason_code("HW_FAILURE")}})))
                       .status_value());
  RunLoopUntilIdle();
  ASSERT_TRUE(child->last_health_check().has_value());
  EXPECT_EQ(fuchsia_driver_framework::HealthStatus::kUnhealthy, child->last_health_check()->status);
  EXPECT_EQ(1u, child->unhealthy_count());
  EXPECT_EQ(0u, child->recovered_count());
  EXPECT_STREQ("ALERT",
               driver_manager::Node::HealthCheckLevelString(child->last_health_check()->level));
  ASSERT_EQ(1u, child->health_history().size());
  EXPECT_EQ("HW_FAILURE", child->health_history().back().reason_code);
  EXPECT_STREQ("ALERT",
               driver_manager::Node::HealthCheckLevelString(child->health_history().back().level));

  EXPECT_EQ(ZX_OK, child_driver
                       .SendHealthAlert(fuchsia_driver_framework::HealthAlert::WithSelfFault(
                           fuchsia_driver_framework::HealthCheckResponse{}))
                       .status_value());
  RunLoopUntilIdle();
  EXPECT_EQ(1u, child->unhealthy_count());
  EXPECT_EQ(1u, child->recovered_count());

  // UNHEALTHY -> DEGRADED increments unhealthy/recovered properly.
  EXPECT_EQ(ZX_OK, child_driver
                       .SendHealthAlert(fuchsia_driver_framework::HealthAlert::WithSelfFault(
                           fuchsia_driver_framework::HealthCheckResponse().conditions(
                               {{fuchsia_driver_framework::HealthCondition()
                                     .status(fuchsia_driver_framework::HealthStatus::kUnhealthy)
                                     .reason_code("HW_FAILURE2")}})))
                       .status_value());
  RunLoopUntilIdle();
  EXPECT_EQ(2u, child->unhealthy_count());

  EXPECT_EQ(ZX_OK, child_driver
                       .SendHealthAlert(fuchsia_driver_framework::HealthAlert::WithSelfFault(
                           fuchsia_driver_framework::HealthCheckResponse().conditions(
                               {{fuchsia_driver_framework::HealthCondition()
                                     .status(fuchsia_driver_framework::HealthStatus::kDegraded)
                                     .reason_code("DEG_REASON")}})))
                       .status_value());
  RunLoopUntilIdle();
  EXPECT_EQ(2u, child->unhealthy_count());
  EXPECT_EQ(2u, child->recovered_count());
}

TEST_F(Dfv2NodeTest, DriverRestartPreservesHealthCountersAndHistory) {
  auto node = CreateNode("test-restart-counters");
  StartTestDriver(node);
  auto [driver_server_end, node_client_end] =
      node_manager->driver_host().TakeDriver("test-restart-counters");
  FakeDriver fake_driver(dispatcher(), std::move(driver_server_end), std::move(node_client_end));

  EXPECT_EQ(ZX_OK, fake_driver
                       .SendHealthAlert(fuchsia_driver_framework::HealthAlert::WithSelfFault(
                           fuchsia_driver_framework::HealthCheckResponse().conditions(
                               {{fuchsia_driver_framework::HealthCondition()
                                     .status(fuchsia_driver_framework::HealthStatus::kUnhealthy)
                                     .reason_code("CRASH_SOON")}})))
                       .status_value());
  RunLoopUntilIdle();

  EXPECT_EQ(1u, node->unhealthy_count());
  EXPECT_EQ(0u, node->recovered_count());
  ASSERT_EQ(1u, node->health_history().size());

  // Simulate a driver restart.
  node->ResetHealthCheckState();

  // Counters and history must be preserved, and DRIVER_STARTED pushed.
  EXPECT_EQ(1u, node->unhealthy_count());
  EXPECT_EQ(0u, node->recovered_count());
  ASSERT_EQ(2u, node->health_history().size());
  EXPECT_EQ("DRIVER_STARTED", node->health_history().back().reason_code);
  EXPECT_FALSE(node->last_health_check().has_value());

  // A crash loop collapses into a single DRIVER_STARTED marker (refreshed in place) so the fault
  // that caused it is never evicted from the bounded history.
  RunLoopFor(zx::sec(1));
  const zx::time second_restart = Now();
  node->ResetHealthCheckState();
  node->ResetHealthCheckState();
  ASSERT_EQ(2u, node->health_history().size());
  EXPECT_EQ("CRASH_SOON", node->health_history().front().reason_code);
  EXPECT_EQ("DRIVER_STARTED", node->health_history().back().reason_code);
  EXPECT_EQ(second_restart, node->health_history().back().timestamp);

  // The first OK after the restart ends the episode: it is recorded in the history and counts as
  // a recovery even though last_health_check_ was cleared by the restart.
  EXPECT_EQ(ZX_OK, fake_driver
                       .SendHealthAlert(fuchsia_driver_framework::HealthAlert::WithSelfFault(
                           fuchsia_driver_framework::HealthCheckResponse{}))
                       .status_value());
  RunLoopUntilIdle();
  EXPECT_EQ(1u, node->unhealthy_count());
  EXPECT_EQ(1u, node->recovered_count());
  ASSERT_EQ(3u, node->health_history().size());
  EXPECT_EQ(fuchsia_driver_framework::HealthStatus::kOk, node->health_history().back().status);

  // A restart of a healthy node still marks the history, and a second fault starts a new episode.
  node->ResetHealthCheckState();
  EXPECT_EQ(ZX_OK, fake_driver
                       .SendHealthAlert(fuchsia_driver_framework::HealthAlert::WithSelfFault(
                           fuchsia_driver_framework::HealthCheckResponse().conditions(
                               {{fuchsia_driver_framework::HealthCondition()
                                     .status(fuchsia_driver_framework::HealthStatus::kUnhealthy)
                                     .reason_code("CRASH_AGAIN")}})))
                       .status_value());
  RunLoopUntilIdle();
  EXPECT_EQ(2u, node->unhealthy_count());
  EXPECT_EQ(1u, node->recovered_count());
  ASSERT_EQ(5u, node->health_history().size());
  EXPECT_EQ("CRASH_AGAIN", node->health_history().back().reason_code);
}

TEST_F(Dfv2NodeTest, HealthHistoryTruncatesMessagesOnUtf8Boundary) {
  auto node = CreateNode("test-utf8-truncation");
  StartTestDriver(node);
  auto [driver_server_end, node_client_end] =
      node_manager->driver_host().TakeDriver("test-utf8-truncation");
  FakeDriver fake_driver(dispatcher(), std::move(driver_server_end), std::move(node_client_end));

  // 255 ASCII bytes followed by a 3-byte code point that straddles the 256-byte cap, then more.
  std::string message(255, 'a');
  message += "\xe2\x82\xac";
  message += std::string(20, 'b');
  EXPECT_EQ(ZX_OK, fake_driver
                       .SendHealthAlert(fuchsia_driver_framework::HealthAlert::WithSelfFault(
                           fuchsia_driver_framework::HealthCheckResponse().conditions(
                               {{fuchsia_driver_framework::HealthCondition()
                                     .status(fuchsia_driver_framework::HealthStatus::kUnhealthy)
                                     .reason_code("LONG_MESSAGE")
                                     .message(message)}})))
                       .status_value());
  RunLoopUntilIdle();
  ASSERT_EQ(1u, node->health_history().size());
  // The split code point is dropped entirely rather than leaving a dangling lead byte.
  EXPECT_EQ(255u, node->health_history().back().message.size());
  EXPECT_EQ(std::string(255, 'a'), node->health_history().back().message);
}

TEST_F(Dfv2NodeTest, MaskedOkPingDoesNotAppendDuplicateHistoryEntries) {
  auto node = CreateNode("test-masked-ping-history");
  StartTestDriver(node);
  auto [driver_server_end, node_client_end] =
      node_manager->driver_host().TakeDriver("test-masked-ping-history");
  FakeDriver fake_driver(dispatcher(), std::move(driver_server_end), std::move(node_client_end));

  fake_driver.SetHealthCheckCallback(
      [](const fuchsia_driver_framework::HealthCheckRequest& req)
          -> fit::result<fuchsia_driver_framework::HealthCheckError,
                         fuchsia_driver_framework::HealthCheckResponse> {
        if (req == fuchsia_driver_framework::HealthCheckRequest::kFast) {
          return fit::ok(fuchsia_driver_framework::HealthCheckResponse().conditions(
              {{fuchsia_driver_framework::HealthCondition()
                    .status(fuchsia_driver_framework::HealthStatus::kUnhealthy)
                    .reason_code("FAST_FAULT")}}));
        }
        return fit::ok(fuchsia_driver_framework::HealthCheckResponse{});
      });

  node->RunHealthCheck(fuchsia_driver_framework::HealthCheckRequest::kFast, [](auto) {});
  RunLoopUntilIdle();
  ASSERT_EQ(1u, node->health_history().size());
  EXPECT_EQ("FAST_FAULT", node->health_history().back().reason_code);

  // Subsequent OK PINGs are masked by the retained FAST_FAULT and must not append duplicate
  // transition history entries.
  node->RunHealthCheck(fuchsia_driver_framework::HealthCheckRequest::kPing, [](auto) {});
  RunLoopUntilIdle();
  EXPECT_EQ(1u, node->health_history().size());

  node->RunHealthCheck(fuchsia_driver_framework::HealthCheckRequest::kPing, [](auto) {});
  RunLoopUntilIdle();
  EXPECT_EQ(1u, node->health_history().size());
}

}  // namespace

TEST_F(Dfv2NodeTest, OnHealthAlertUpstreamNeighborFaultCompositeParents) {
  auto bus_a = CreateNode("bus-a");
  auto bus_b = CreateNode("bus-b");
  auto owned_b = CreateNode("owned-b", bus_b);
  auto [owned_b_client, owned_b_server] = fidl::Endpoints<fuchsia_driver_framework::Node>::Create();
  owned_b->SetOwnedByParent(std::move(owned_b_server));
  auto frag_a = CreateNode("frag-a", bus_a);
  auto frag_b = CreateNode("frag-b", owned_b);
  frag_a->MarkAsCompositeParent();
  frag_b->MarkAsCompositeParent();

  std::vector<fuchsia_driver_framework::NodePropertyEntry2> parent_props{
      {"frag-a", {}},
      {"frag-b", {}},
  };
  auto composite = CreateCompositeNode("composite-ns", {frag_a, frag_b}, parent_props);

  StartTestDriver(bus_a);
  auto [bus_a_server, bus_a_node] = node_manager->driver_host().TakeDriver("bus-a");
  FakeDriver bus_a_driver(dispatcher(), std::move(bus_a_server), std::move(bus_a_node));

  StartTestDriver(bus_b);
  auto [bus_b_server, bus_b_node] = node_manager->driver_host().TakeDriver("bus-b");
  FakeDriver bus_b_driver(dispatcher(), std::move(bus_b_server), std::move(bus_b_node));

  StartTestDriver(composite);
  auto [comp_server, comp_node] = node_manager->driver_host().TakeDriver("composite-ns");
  FakeDriver comp_driver(dispatcher(), std::move(comp_server), std::move(comp_node));

  size_t bus_a_probes = 0;
  size_t bus_b_probes = 0;
  bus_a_driver.SetHealthCheckCallback(
      [&bus_a_probes](const fuchsia_driver_framework::HealthCheckRequest& req) {
        bus_a_probes++;
        return fit::ok(fuchsia_driver_framework::HealthCheckResponse{});
      });
  bus_b_driver.SetHealthCheckCallback(
      [&bus_b_probes](const fuchsia_driver_framework::HealthCheckRequest& req) {
        bus_b_probes++;
        return fit::ok(fuchsia_driver_framework::HealthCheckResponse{});
      });

  ASSERT_EQ(ZX_OK,
            comp_driver
                .SendHealthAlert(fuchsia_driver_framework::HealthAlert::WithUpstreamNeighborFault(
                    fuchsia_driver_framework::HealthCheckResponse{}))
                .status_value());
  RunLoopUntilIdle();

  EXPECT_EQ(1u, bus_a_probes);
  EXPECT_EQ(1u, bus_b_probes);
}

TEST_F(Dfv2NodeTest, OnHealthAlertUpstreamNeighborFaultCooldownCoalescesStorm) {
  auto parent = CreateNode("parent-cd");
  auto child_1 = CreateNode("child-cd-1", parent);
  auto child_2 = CreateNode("child-cd-2", parent);

  StartTestDriver(parent);
  auto [parent_server, parent_node_client] = node_manager->driver_host().TakeDriver("parent-cd");
  FakeDriver parent_driver(dispatcher(), std::move(parent_server), std::move(parent_node_client));

  StartTestDriver(child_1);
  auto [c1_server, c1_node_client] = node_manager->driver_host().TakeDriver("child-cd-1");
  FakeDriver c1_driver(dispatcher(), std::move(c1_server), std::move(c1_node_client));

  StartTestDriver(child_2);
  auto [c2_server, c2_node_client] = node_manager->driver_host().TakeDriver("child-cd-2");
  FakeDriver c2_driver(dispatcher(), std::move(c2_server), std::move(c2_node_client));

  size_t parent_probes = 0;
  parent_driver.SetHealthCheckCallback(
      [&parent_probes](const fuchsia_driver_framework::HealthCheckRequest& req) {
        parent_probes++;
        return fit::ok(fuchsia_driver_framework::HealthCheckResponse{});
      });

  // First alert from child_1 probes parent.
  ASSERT_EQ(ZX_OK,
            c1_driver
                .SendHealthAlert(fuchsia_driver_framework::HealthAlert::WithUpstreamNeighborFault(
                    fuchsia_driver_framework::HealthCheckResponse{}))
                .status_value());
  RunLoopUntilIdle();
  EXPECT_EQ(1u, parent_probes);

  // Duplicate alert from child_1 within cooldown is coalesced.
  ASSERT_EQ(ZX_OK,
            c1_driver
                .SendHealthAlert(fuchsia_driver_framework::HealthAlert::WithUpstreamNeighborFault(
                    fuchsia_driver_framework::HealthCheckResponse{}))
                .status_value());
  RunLoopUntilIdle();
  EXPECT_EQ(1u, parent_probes);

  // Alert from sibling child_2 within cooldown also avoids re-probing the same parent.
  ASSERT_EQ(ZX_OK,
            c2_driver
                .SendHealthAlert(fuchsia_driver_framework::HealthAlert::WithUpstreamNeighborFault(
                    fuchsia_driver_framework::HealthCheckResponse{}))
                .status_value());
  RunLoopUntilIdle();
  EXPECT_EQ(1u, parent_probes);

  // Advance virtual time past kNeighborAlertCooldown; next alert probes parent again.
  RunLoopFor(driver_manager::Node::kNeighborAlertCooldown);
  ASSERT_EQ(ZX_OK,
            c1_driver
                .SendHealthAlert(fuchsia_driver_framework::HealthAlert::WithUpstreamNeighborFault(
                    fuchsia_driver_framework::HealthCheckResponse{}))
                .status_value());
  RunLoopUntilIdle();
  EXPECT_EQ(2u, parent_probes);
}

TEST_F(Dfv2NodeTest, OnHealthAlertNeighborFaultSweepsNamedSideOnly) {
  auto parent = CreateNode("parent-dir");
  auto middle = CreateNode("middle-dir", parent);
  auto child = CreateNode("child-dir", middle);

  StartTestDriver(parent);
  auto [parent_server, parent_node_client] = node_manager->driver_host().TakeDriver("parent-dir");
  FakeDriver parent_driver(dispatcher(), std::move(parent_server), std::move(parent_node_client));

  StartTestDriver(middle);
  auto [middle_server, middle_node_client] = node_manager->driver_host().TakeDriver("middle-dir");
  FakeDriver middle_driver(dispatcher(), std::move(middle_server), std::move(middle_node_client));

  StartTestDriver(child);
  auto [child_server, child_node_client] = node_manager->driver_host().TakeDriver("child-dir");
  FakeDriver child_driver(dispatcher(), std::move(child_server), std::move(child_node_client));

  size_t parent_probes = 0;
  size_t child_probes = 0;
  parent_driver.SetHealthCheckCallback(
      [&parent_probes](const fuchsia_driver_framework::HealthCheckRequest& req)
          -> fit::result<fuchsia_driver_framework::HealthCheckError,
                         fuchsia_driver_framework::HealthCheckResponse> {
        EXPECT_EQ(fuchsia_driver_framework::HealthCheckRequest::kFast, req);
        parent_probes++;
        return fit::ok(fuchsia_driver_framework::HealthCheckResponse{});
      });
  child_driver.SetHealthCheckCallback(
      [&child_probes](const fuchsia_driver_framework::HealthCheckRequest& req)
          -> fit::result<fuchsia_driver_framework::HealthCheckError,
                         fuchsia_driver_framework::HealthCheckResponse> {
        EXPECT_EQ(fuchsia_driver_framework::HealthCheckRequest::kFast, req);
        child_probes++;
        return fit::ok(fuchsia_driver_framework::HealthCheckResponse{{
            .conditions = {{{{
                .status = fuchsia_driver_framework::HealthStatus::kDegraded,
                .reason_code = "CHILD_DEGRADED",
            }}}},
        }});
      });

  // upstream_neighbor_fault probes only the parents (what the reporter depends on).
  ASSERT_EQ(ZX_OK,
            middle_driver
                .SendHealthAlert(fuchsia_driver_framework::HealthAlert::WithUpstreamNeighborFault(
                    fuchsia_driver_framework::HealthCheckResponse{}))
                .status_value());
  RunLoopUntilIdle();
  EXPECT_EQ(1u, parent_probes);
  EXPECT_EQ(0u, child_probes);
  ASSERT_TRUE(parent->last_health_check().has_value());
  EXPECT_EQ(fuchsia_driver_framework::HealthStatus::kOk, parent->last_health_check()->status);

  // downstream_neighbor_fault probes only the children (what depends on the reporter). It is sent
  // immediately after the upstream alert: alerts are not coalesced per reporter, so an alert of a
  // different type within kNeighborAlertCooldown still sweeps its own side.
  ASSERT_EQ(ZX_OK,
            middle_driver
                .SendHealthAlert(fuchsia_driver_framework::HealthAlert::WithDownstreamNeighborFault(
                    fuchsia_driver_framework::HealthCheckResponse{}))
                .status_value());
  RunLoopUntilIdle();
  EXPECT_EQ(1u, parent_probes);
  EXPECT_EQ(1u, child_probes);
  ASSERT_TRUE(child->last_health_check().has_value());
  EXPECT_EQ(fuchsia_driver_framework::HealthStatus::kDegraded, child->last_health_check()->status);
  EXPECT_EQ("CHILD_DEGRADED", child->last_health_check()->first_reason_code());

  // Neighbor fault alerts do not overwrite the reporter's own record.
  EXPECT_FALSE(middle->last_health_check().has_value());
}

TEST_F(Dfv2NodeTest, OnHealthAlertSelfFaultRecordsAndPingsParent) {
  auto parent = CreateNode("parent-sf");
  auto child = CreateNode("child-sf", parent);

  StartTestDriver(parent);
  auto [parent_server, parent_node_client] = node_manager->driver_host().TakeDriver("parent-sf");
  FakeDriver parent_driver(dispatcher(), std::move(parent_server), std::move(parent_node_client));

  StartTestDriver(child);
  auto [child_server, child_node_client] = node_manager->driver_host().TakeDriver("child-sf");
  FakeDriver child_driver(dispatcher(), std::move(child_server), std::move(child_node_client));

  std::optional<fuchsia_driver_framework::HealthCheckRequest> parent_check_level;
  size_t parent_ping_count = 0;
  parent_driver.SetHealthCheckCallback(
      [&parent_check_level,
       &parent_ping_count](const fuchsia_driver_framework::HealthCheckRequest& req)
          -> fit::result<fuchsia_driver_framework::HealthCheckError,
                         fuchsia_driver_framework::HealthCheckResponse> {
        parent_check_level = req;
        parent_ping_count++;
        return fit::ok(fuchsia_driver_framework::HealthCheckResponse{});
      });

  ASSERT_EQ(ZX_OK, child_driver
                       .SendHealthAlert(fuchsia_driver_framework::HealthAlert::WithSelfFault(
                           fuchsia_driver_framework::HealthCheckResponse{{
                               .conditions = {{{{
                                   .status = fuchsia_driver_framework::HealthStatus::kUnhealthy,
                                   .reason_code = "FW_CRASH",
                                   .message = "Firmware crashed",
                               }}}},
                           }}))
                       .status_value());
  RunLoopUntilIdle();

  ASSERT_TRUE(child->last_health_check().has_value());
  EXPECT_EQ(fuchsia_driver_framework::HealthStatus::kUnhealthy, child->last_health_check()->status);
  ASSERT_EQ(1u, child->last_health_check()->conditions.size());
  EXPECT_EQ("FW_CRASH", child->last_health_check()->first_reason_code());
  EXPECT_EQ("Firmware crashed", child->last_health_check()->conditions[0].message());

  ASSERT_TRUE(parent_check_level.has_value());
  EXPECT_EQ(fuchsia_driver_framework::HealthCheckRequest::kPing, *parent_check_level);
  EXPECT_EQ(1u, parent_ping_count);
  ASSERT_TRUE(parent->last_health_check().has_value());
  EXPECT_EQ(fuchsia_driver_framework::HealthStatus::kOk, parent->last_health_check()->status);

  // A second SELF_FAULT within kNeighborAlertCooldown always records the faulting node's latest
  // details, but coalesces the parent PING probe.
  ASSERT_EQ(ZX_OK, child_driver
                       .SendHealthAlert(fuchsia_driver_framework::HealthAlert::WithSelfFault(
                           fuchsia_driver_framework::HealthCheckResponse{{
                               .conditions = {{{{
                                   .status = fuchsia_driver_framework::HealthStatus::kUnhealthy,
                                   .reason_code = "FW_CRASH_2",
                                   .message = "Second crash",
                               }}}},
                           }}))
                       .status_value());
  RunLoopUntilIdle();
  EXPECT_EQ("FW_CRASH_2", child->last_health_check()->first_reason_code());
  EXPECT_EQ(1u, parent_ping_count);

  // However, an UpstreamNeighborFault alert within the same cooldown window must NOT be suppressed
  // by the earlier kPing liveness check—it must still escalate and run a kFast probe on the parent.
  ASSERT_EQ(ZX_OK,
            child_driver
                .SendHealthAlert(fuchsia_driver_framework::HealthAlert::WithUpstreamNeighborFault(
                    fuchsia_driver_framework::HealthCheckResponse{}))
                .status_value());
  RunLoopUntilIdle();
  EXPECT_EQ(2u, parent_ping_count);
  EXPECT_EQ(fuchsia_driver_framework::HealthCheckRequest::kFast, *parent_check_level);
}

TEST_F(Dfv2NodeTest, StartDriverPowerElementOptIn) {
  ASSERT_FALSE(node_manager->SuspendEnabled());

  // 0. When platform suspend is disabled and IsHermeticPowerTest() is false, drivers requesting
  // suspend_enabled or power_managed_dispatchers_enabled do not create power elements.
  auto node_no_platform_suspend = CreateNode("node_no_platform_suspend");
  ASSERT_FALSE(node_no_platform_suspend->IsHermeticPowerTest());
  StartTestDriver(node_no_platform_suspend, {.suspend_enabled = true});
  ASSERT_FALSE(node_manager->SuspendEnabled());
  ASSERT_TRUE(node_no_platform_suspend->is_bound());
  EXPECT_EQ(0, node_manager->create_power_element_calls());
  EXPECT_FALSE(node_no_platform_suspend->HasActivePowerElement());

  auto node_pm_no_platform_suspend = CreateNode("node_pm_no_platform_suspend");
  ASSERT_FALSE(node_pm_no_platform_suspend->IsHermeticPowerTest());
  StartTestDriver(node_pm_no_platform_suspend, {.power_managed_dispatchers_enabled = true});
  ASSERT_FALSE(node_manager->SuspendEnabled());
  ASSERT_TRUE(node_pm_no_platform_suspend->is_bound());
  EXPECT_EQ(0, node_manager->create_power_element_calls());
  EXPECT_FALSE(node_pm_no_platform_suspend->HasActivePowerElement());

  node_manager->set_suspend_enabled(true);

  // 1. Default driver (neither suspend_enabled nor power_managed_dispatchers_enabled) -> no PE
  auto node_default = CreateNode("node_default");
  StartTestDriver(node_default);
  EXPECT_EQ(0, node_manager->create_power_element_calls());
  EXPECT_FALSE(node_default->HasActivePowerElement());

  // 2. Driver with suspend_enabled: "true" -> PE created
  auto node_suspend = CreateNode("node_suspend");
  StartTestDriver(node_suspend, {.suspend_enabled = true});
  EXPECT_EQ(1, node_manager->create_power_element_calls());
  EXPECT_TRUE(node_suspend->HasActivePowerElement());

  // 3. Driver with power_managed_dispatchers_enabled: "true" -> PE created
  auto node_pm = CreateNode("node_pm");
  StartTestDriver(node_pm, {.power_managed_dispatchers_enabled = true});
  EXPECT_EQ(2, node_manager->create_power_element_calls());
  EXPECT_TRUE(node_pm->HasActivePowerElement());
}

TEST_F(Dfv2NodeTest, AncestorPowerDependencySkipsNonPowerEnabledNodes) {
  node_manager->set_suspend_enabled(true);

  // Linear chain: grandparent (PE) -> parent (bound, no PE) -> child (PE)
  auto grandparent = CreateNode("grandparent");
  StartTestDriver(grandparent, {.suspend_enabled = true});
  ASSERT_TRUE(grandparent->HasActivePowerElement());

  zx_info_handle_basic_t gp_token_info;
  ASSERT_EQ(grandparent->DuplicatePowerToken().get_info(ZX_INFO_HANDLE_BASIC, &gp_token_info,
                                                        sizeof(gp_token_info), nullptr, nullptr),
            ZX_OK);

  auto parent = CreateNode("parent", grandparent);
  StartTestDriver(parent);  // bound, but no PE
  ASSERT_TRUE(parent->is_bound());
  ASSERT_FALSE(parent->HasActivePowerElement());

  auto child = CreateNode("child", parent);
  StartTestDriver(child, {.suspend_enabled = true});
  ASSERT_TRUE(child->HasActivePowerElement());

  // Child's power dependencies should contain grandparent's token, skipping parent.
  ASSERT_EQ(1u, node_manager->last_deps().size());
  ASSERT_TRUE(node_manager->last_deps()[0].requires_token().has_value());
  EXPECT_EQ(1u, node_manager->last_deps()[0].dependent_level());
  EXPECT_EQ((std::vector<uint8_t>{1}), node_manager->last_deps()[0].requires_level_by_preference());
  zx_info_handle_basic_t child_dep_info;
  ASSERT_EQ(node_manager->last_deps()[0].requires_token()->get_info(
                ZX_INFO_HANDLE_BASIC, &child_dep_info, sizeof(child_dep_info), nullptr, nullptr),
            ZX_OK);
  EXPECT_EQ(child_dep_info.koid, gp_token_info.koid);

  // Composite DAG:
  // comp_p1 (bound, no PE) with parent comp_gp1 (PE)
  // comp_p2 (PE)
  auto comp_gp1 = CreateNode("comp_gp1");
  StartTestDriver(comp_gp1, {.suspend_enabled = true});
  zx_info_handle_basic_t comp_gp1_info;
  ASSERT_EQ(comp_gp1->DuplicatePowerToken().get_info(ZX_INFO_HANDLE_BASIC, &comp_gp1_info,
                                                     sizeof(comp_gp1_info), nullptr, nullptr),
            ZX_OK);

  auto comp_p1 = CreateNode("comp_p1", comp_gp1);
  StartTestDriver(comp_p1);  // bound, no PE
  ASSERT_FALSE(comp_p1->HasActivePowerElement());

  auto comp_p2 = CreateNode("comp_p2");
  StartTestDriver(comp_p2, {.suspend_enabled = true});
  zx_info_handle_basic_t comp_p2_info;
  ASSERT_EQ(comp_p2->DuplicatePowerToken().get_info(ZX_INFO_HANDLE_BASIC, &comp_p2_info,
                                                    sizeof(comp_p2_info), nullptr, nullptr),
            ZX_OK);

  auto composite = CreateCompositeNode("composite_pe", {comp_p1, comp_p2}, {{}, {}});
  StartTestDriver(composite, {.suspend_enabled = true});
  ASSERT_TRUE(composite->HasActivePowerElement());
  ASSERT_EQ(2u, node_manager->last_deps().size());

  std::set<zx_koid_t> dep_koids;
  for (const auto& dep : node_manager->last_deps()) {
    ASSERT_TRUE(dep.requires_token().has_value());
    EXPECT_EQ(1u, dep.dependent_level());
    EXPECT_EQ((std::vector<uint8_t>{1}), dep.requires_level_by_preference());
    zx_info_handle_basic_t info;
    ASSERT_EQ(
        dep.requires_token()->get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr),
        ZX_OK);
    dep_koids.insert(info.koid);
  }
  EXPECT_TRUE(dep_koids.count(comp_gp1_info.koid));
  EXPECT_TRUE(dep_koids.count(comp_p2_info.koid));
}

TEST_F(Dfv2NodeTest, RestartFamilyRootWithoutPowerElementPropagatesOverridesToDescendants) {
  ASSERT_FALSE(node_manager->SuspendEnabled());

  auto family_root = CreateNode("family_root");

  zx::event cpu_token;
  ASSERT_EQ(zx::event::create(0, &cpu_token), ZX_OK);
  zx::event cpu_token_copy;
  ASSERT_EQ(cpu_token.duplicate(ZX_RIGHT_SAME_RIGHTS, &cpu_token_copy), ZX_OK);
  family_root->SetCpuTokenOverride(std::move(cpu_token_copy));

  zx::event dep_token;
  ASSERT_EQ(zx::event::create(0, &dep_token), ZX_OK);
  zx::event dep_token_copy;
  ASSERT_EQ(dep_token.duplicate(ZX_RIGHT_SAME_RIGHTS, &dep_token_copy), ZX_OK);

  std::vector<fuchsia_power_broker::LevelDependency> overrides;
  overrides.push_back(fuchsia_power_broker::LevelDependency{{
      .dependent_level = 1,
      .requires_token = std::move(dep_token_copy),
      .requires_level_by_preference = std::vector<uint8_t>{1},
  }});
  family_root->SetPowerDependencyOverrides(std::move(overrides));

  // Start family_root WITHOUT power element opt-in.
  StartTestDriver(family_root);
  ASSERT_TRUE(family_root->is_bound());
  ASSERT_FALSE(family_root->HasActivePowerElement());
  ASSERT_TRUE(family_root->IsHermeticPowerTest());

  // Add child under family_root and start it WITH power element opt-in.
  auto child = CreateNode("child", family_root);
  EXPECT_TRUE(child->IsHermeticPowerTest());
  StartTestDriver(child, {.suspend_enabled = true});
  ASSERT_FALSE(node_manager->SuspendEnabled());
  ASSERT_TRUE(child->HasActivePowerElement());

  // Child should have inherited both the power_dependency_overrides_ and cpu_token_override_
  // from family_root since family_root has no power element of its own.
  ASSERT_EQ(1u, node_manager->last_deps().size());
  ASSERT_TRUE(node_manager->last_deps()[0].requires_token().has_value());
  EXPECT_EQ(1u, node_manager->last_deps()[0].dependent_level());
  EXPECT_EQ((std::vector<uint8_t>{1}), node_manager->last_deps()[0].requires_level_by_preference());
  zx_info_handle_basic_t info;
  zx_info_handle_basic_t expected_info;
  ASSERT_EQ(node_manager->last_deps()[0].requires_token()->get_info(ZX_INFO_HANDLE_BASIC, &info,
                                                                    sizeof(info), nullptr, nullptr),
            ZX_OK);
  ASSERT_EQ(dep_token.get_info(ZX_INFO_HANDLE_BASIC, &expected_info, sizeof(expected_info), nullptr,
                               nullptr),
            ZX_OK);
  EXPECT_EQ(info.koid, expected_info.koid);

  ASSERT_TRUE(node_manager->last_cpu_token_override().has_value());
  ASSERT_EQ(node_manager->last_cpu_token_override()->get_info(ZX_INFO_HANDLE_BASIC, &info,
                                                              sizeof(info), nullptr, nullptr),
            ZX_OK);
  ASSERT_EQ(cpu_token.get_info(ZX_INFO_HANDLE_BASIC, &expected_info, sizeof(expected_info), nullptr,
                               nullptr),
            ZX_OK);
  EXPECT_EQ(info.koid, expected_info.koid);
}

TEST_F(Dfv2NodeTest, IsHermeticPowerTestCompositeAndDiamondAncestors) {
  ASSERT_FALSE(node_manager->SuspendEnabled());

  // 1. Multi-parent composite where Parent B (primary/first parent) has no hermetic test markers
  // and a deep ancestor chain, while Parent A (second parent) has power_dependency_overrides_.
  auto b_root = CreateNode("b_root");
  StartTestDriver(b_root);
  auto b_mid = CreateNode("b_mid", b_root);
  StartTestDriver(b_mid);
  auto parent_b = CreateNode("parent_b", b_mid);
  StartTestDriver(parent_b);
  ASSERT_FALSE(parent_b->IsHermeticPowerTest());

  auto parent_a = CreateNode("parent_a");
  zx::event parent_a_dep_token;
  ASSERT_EQ(zx::event::create(0, &parent_a_dep_token), ZX_OK);
  zx::event parent_a_dep_copy;
  ASSERT_EQ(parent_a_dep_token.duplicate(ZX_RIGHT_SAME_RIGHTS, &parent_a_dep_copy), ZX_OK);
  std::vector<fuchsia_power_broker::LevelDependency> parent_a_overrides;
  parent_a_overrides.push_back(fuchsia_power_broker::LevelDependency{{
      .dependent_level = 1,
      .requires_token = std::move(parent_a_dep_copy),
      .requires_level_by_preference = std::vector<uint8_t>{1},
  }});
  parent_a->SetPowerDependencyOverrides(std::move(parent_a_overrides));
  StartTestDriver(parent_a);
  ASSERT_FALSE(parent_a->HasActivePowerElement());
  ASSERT_TRUE(parent_a->IsHermeticPowerTest());

  auto composite = CreateCompositeNode("composite_hermetic", {parent_b, parent_a}, {{}, {}});
  EXPECT_TRUE(composite->IsHermeticPowerTest());

  StartTestDriver(composite, {.suspend_enabled = true});
  ASSERT_FALSE(node_manager->SuspendEnabled());
  ASSERT_TRUE(composite->HasActivePowerElement());
  ASSERT_EQ(1u, node_manager->last_deps().size());
  ASSERT_TRUE(node_manager->last_deps()[0].requires_token().has_value());
  EXPECT_EQ((std::vector<uint8_t>{1}), node_manager->last_deps()[0].requires_level_by_preference());

  zx_info_handle_basic_t dep_info;
  zx_info_handle_basic_t expected_info;
  ASSERT_EQ(node_manager->last_deps()[0].requires_token()->get_info(
                ZX_INFO_HANDLE_BASIC, &dep_info, sizeof(dep_info), nullptr, nullptr),
            ZX_OK);
  ASSERT_EQ(parent_a_dep_token.get_info(ZX_INFO_HANDLE_BASIC, &expected_info, sizeof(expected_info),
                                        nullptr, nullptr),
            ZX_OK);
  EXPECT_EQ(dep_info.koid, expected_info.koid);

  // 2. Diamond ancestor topology: diamond_root -> {diamond_left, diamond_right} ->
  // diamond_composite.
  auto diamond_root = CreateNode("diamond_root");
  StartTestDriver(diamond_root);
  auto diamond_left = CreateNode("diamond_left", diamond_root);
  StartTestDriver(diamond_left);
  auto diamond_right = CreateNode("diamond_right", diamond_root);
  StartTestDriver(diamond_right);
  auto diamond_composite =
      CreateCompositeNode("diamond_composite", {diamond_left, diamond_right}, {{}, {}});

  // Without markers on diamond_root, IsHermeticPowerTest() traverses the diamond and returns false.
  EXPECT_FALSE(diamond_composite->IsHermeticPowerTest());

  // Setting power_dependency_overrides_ on diamond_root makes diamond_composite detect hermetic
  // test mode across 2 levels and deduplicate the shared ancestor's dependency token.
  zx::event diamond_dep_token;
  ASSERT_EQ(zx::event::create(0, &diamond_dep_token), ZX_OK);
  zx::event diamond_dep_copy;
  ASSERT_EQ(diamond_dep_token.duplicate(ZX_RIGHT_SAME_RIGHTS, &diamond_dep_copy), ZX_OK);
  std::vector<fuchsia_power_broker::LevelDependency> diamond_overrides;
  diamond_overrides.push_back(fuchsia_power_broker::LevelDependency{{
      .dependent_level = 1,
      .requires_token = std::move(diamond_dep_copy),
      .requires_level_by_preference = std::vector<uint8_t>{1},
  }});
  diamond_root->SetPowerDependencyOverrides(std::move(diamond_overrides));

  EXPECT_TRUE(diamond_composite->IsHermeticPowerTest());

  StartTestDriver(diamond_composite, {.suspend_enabled = true});
  ASSERT_FALSE(node_manager->SuspendEnabled());
  ASSERT_TRUE(diamond_composite->HasActivePowerElement());
  ASSERT_EQ(1u, node_manager->last_deps().size());
  ASSERT_TRUE(node_manager->last_deps()[0].requires_token().has_value());
  EXPECT_EQ((std::vector<uint8_t>{1}), node_manager->last_deps()[0].requires_level_by_preference());
  ASSERT_EQ(node_manager->last_deps()[0].requires_token()->get_info(
                ZX_INFO_HANDLE_BASIC, &dep_info, sizeof(dep_info), nullptr, nullptr),
            ZX_OK);
  ASSERT_EQ(diamond_dep_token.get_info(ZX_INFO_HANDLE_BASIC, &expected_info, sizeof(expected_info),
                                       nullptr, nullptr),
            ZX_OK);
  EXPECT_EQ(dep_info.koid, expected_info.koid);
}

TEST_F(Dfv2NodeTest, PowerDependencyOverridesPreserveLevelsAndFallbackToDefault) {
  // 1. Direct overrides preserve non-empty requires_level_by_preference and dependent_level,
  //    while empty/unset preferences fall back to {1}.
  auto direct_node = CreateNode("direct_override");
  zx::event custom_token, empty_pref_token;
  ASSERT_EQ(zx::event::create(0, &custom_token), ZX_OK);
  ASSERT_EQ(zx::event::create(0, &empty_pref_token), ZX_OK);

  zx::event custom_copy, empty_pref_copy;
  ASSERT_EQ(custom_token.duplicate(ZX_RIGHT_SAME_RIGHTS, &custom_copy), ZX_OK);
  ASSERT_EQ(empty_pref_token.duplicate(ZX_RIGHT_SAME_RIGHTS, &empty_pref_copy), ZX_OK);

  std::vector<fuchsia_power_broker::LevelDependency> overrides;
  overrides.push_back(fuchsia_power_broker::LevelDependency{{
      .dependent_level = 2,
      .requires_token = std::move(custom_copy),
      .requires_level_by_preference = std::vector<uint8_t>{3, 1},
      .remove_with_required_element = true,
  }});
  overrides.push_back(fuchsia_power_broker::LevelDependency{{
      .requires_token = std::move(empty_pref_copy),
      .requires_level_by_preference = std::vector<uint8_t>{},
  }});
  direct_node->SetPowerDependencyOverrides(std::move(overrides));

  StartTestDriver(direct_node, {.suspend_enabled = true});
  ASSERT_EQ(2u, node_manager->last_deps().size());
  EXPECT_EQ(2u, node_manager->last_deps()[0].dependent_level());
  EXPECT_EQ((std::vector<uint8_t>{3, 1}),
            node_manager->last_deps()[0].requires_level_by_preference());
  EXPECT_EQ(true, node_manager->last_deps()[0].remove_with_required_element());

  EXPECT_EQ(1u, node_manager->last_deps()[1].dependent_level());
  EXPECT_EQ((std::vector<uint8_t>{1}), node_manager->last_deps()[1].requires_level_by_preference());

  // 2. Non-PE ancestor override also preserves non-empty requires_level_by_preference on
  // descendants.
  auto ancestor = CreateNode("override_ancestor");
  zx::event inherited_token, inherited_copy;
  ASSERT_EQ(zx::event::create(0, &inherited_token), ZX_OK);
  ASSERT_EQ(inherited_token.duplicate(ZX_RIGHT_SAME_RIGHTS, &inherited_copy), ZX_OK);
  std::vector<fuchsia_power_broker::LevelDependency> ancestor_overrides;
  ancestor_overrides.push_back(fuchsia_power_broker::LevelDependency{{
      .dependent_level = 1,
      .requires_token = std::move(inherited_copy),
      .requires_level_by_preference = std::vector<uint8_t>{2},
  }});
  ancestor->SetPowerDependencyOverrides(std::move(ancestor_overrides));
  StartTestDriver(ancestor);
  ASSERT_FALSE(ancestor->HasActivePowerElement());

  auto descendant = CreateNode("override_descendant", ancestor);
  StartTestDriver(descendant, {.suspend_enabled = true});
  ASSERT_EQ(1u, node_manager->last_deps().size());
  EXPECT_EQ(1u, node_manager->last_deps()[0].dependent_level());
  EXPECT_EQ((std::vector<uint8_t>{2}), node_manager->last_deps()[0].requires_level_by_preference());
}

TEST_F(Dfv2NodeTest, MakeDisambiguatorDeterministicAndDistinct) {
  auto is_lowercase_hex16 = [](const std::string& s) {
    return s.size() == 16 && std::all_of(s.begin(), s.end(), [](unsigned char c) {
             return std::isxdigit(c) && !std::isupper(c);
           });
  };

  auto root = CreateNode("root");

  // 1. Deterministic and 16 lowercase hex chars.
  auto dev_a = CreateNode("dev_a", root);
  std::string disamb_a1 = dev_a->MakeDisambiguator();
  std::string disamb_a2 = dev_a->MakeDisambiguator();
  EXPECT_TRUE(is_lowercase_hex16(disamb_a1)) << disamb_a1;
  EXPECT_EQ(disamb_a1, disamb_a2);

  // 2. Moniker-normalization collision ("dev:0" vs "dev.0" both normalize to "dev_0").
  auto colon_node = CreateNode("dev:0", root);
  auto dot_node = CreateNode("dev.0", root);
  EXPECT_EQ(colon_node->MakeComponentMoniker(), dot_node->MakeComponentMoniker());
  EXPECT_NE(colon_node->MakeDisambiguator(), dot_node->MakeDisambiguator());

  // 3. Repeated-name/ancestry collision ("bus" -> "dev" vs "bus" -> "bus" -> "dev").
  auto bus1 = CreateNode("bus", root);
  auto dev_under_bus1 = CreateNode("dev", bus1);
  auto bus2_outer = CreateNode("bus", root);
  auto bus2_inner = CreateNode("bus", bus2_outer);
  auto dev_under_bus2 = CreateNode("dev", bus2_inner);
  EXPECT_NE(dev_under_bus1->MakeDisambiguator(), dev_under_bus2->MakeDisambiguator());

  // 4. Length-prefix boundary collision ("ab" -> "c" vs "a" -> "bc").
  auto ab = CreateNode("ab", root);
  auto ab_c = CreateNode("c", ab);
  auto a = CreateNode("a", root);
  auto a_bc = CreateNode("bc", a);
  EXPECT_NE(ab_c->MakeDisambiguator(), a_bc->MakeDisambiguator());
}

TEST_F(Dfv2NodeTest, OnBindRegistersMemoryAttributionAsynchronously) {
  node_manager->driver_host().set_defer_process_koid_async(true);

  auto [provider_client, provider_server] =
      fidl::Endpoints<fuchsia_memory_attribution::Provider>::Create();
  fidl::BindServer(dispatcher(), std::move(provider_server), &node_manager->memory_attributor());
  fidl::Client<fuchsia_memory_attribution::Provider> provider(std::move(provider_client),
                                                              dispatcher());

  auto node = CreateNode("async_koid_node");
  StartTestDriver(node);
  auto [driver_server_end, node_client_end] =
      node_manager->driver_host().TakeDriver("async_koid_node");
  FakeDriver fake_driver(dispatcher(), std::move(driver_server_end), std::move(node_client_end));

  // Node::OnBind must finish binding immediately without blocking on GetProcessInfo().
  ASSERT_TRUE(node->is_bound());
  ASSERT_TRUE(node->is_running());
  ASSERT_EQ(1u, node_manager->driver_host().pending_process_koid_callbacks_count());
  const auto expected_koid = node->token_koid();
  ASSERT_TRUE(expected_koid.has_value());

  std::optional<std::vector<fuchsia_memory_attribution::AttributionUpdate>> updates;
  provider->Get().Then([&updates](auto& result) {
    ASSERT_TRUE(result.is_ok());
    updates = std::move(result->attributions());
  });
  RunLoopUntilIdle();
  EXPECT_FALSE(updates.has_value());

  constexpr uint64_t kFakeProcessKoid = 4242;
  node_manager->driver_host().CompletePendingProcessKoid(zx::ok(kFakeProcessKoid));
  RunLoopUntilIdle();

  ASSERT_TRUE(updates.has_value());
  ASSERT_EQ(2u, updates->size());
  ASSERT_EQ(fuchsia_memory_attribution::AttributionUpdate::Tag::kAdd, (*updates)[0].Which());
  EXPECT_EQ(*expected_koid, (*updates)[0].add()->identifier());
  ASSERT_EQ(fuchsia_memory_attribution::AttributionUpdate::Tag::kUpdate, (*updates)[1].Which());
  EXPECT_EQ(*expected_koid, (*updates)[1].update()->identifier());
  ASSERT_EQ(1u, (*updates)[1].update()->resources()->data()->resources().size());
  EXPECT_EQ(kFakeProcessKoid,
            (*updates)[1].update()->resources()->data()->resources()[0].kernel_object().value());

  updates.reset();
  provider->Get().Then([&updates](auto& result) {
    ASSERT_TRUE(result.is_ok());
    updates = std::move(result->attributions());
  });

  node->Remove(driver_manager::RemovalSet::kAll, nullptr);
  RunLoopUntilIdle();
  ASSERT_EQ(driver_manager::NodeState::kDestroyed, node->GetNodeState());

  ASSERT_TRUE(updates.has_value());
  ASSERT_EQ(1u, updates->size());
  ASSERT_EQ(fuchsia_memory_attribution::AttributionUpdate::Tag::kRemove, (*updates)[0].Which());
  EXPECT_EQ(*expected_koid, (*updates)[0].remove().value());
}

TEST_F(Dfv2NodeTest, OnBindSkipsLateMemoryAttributionAfterShutdown) {
  node_manager->driver_host().set_defer_process_koid_async(true);

  auto [provider_client, provider_server] =
      fidl::Endpoints<fuchsia_memory_attribution::Provider>::Create();
  fidl::BindServer(dispatcher(), std::move(provider_server), &node_manager->memory_attributor());
  fidl::Client<fuchsia_memory_attribution::Provider> provider(std::move(provider_client),
                                                              dispatcher());

  auto node = CreateNode("shutdown_before_koid_node");
  StartTestDriver(node);
  auto [driver_server_end, node_client_end] =
      node_manager->driver_host().TakeDriver("shutdown_before_koid_node");
  FakeDriver fake_driver(dispatcher(), std::move(driver_server_end), std::move(node_client_end));

  ASSERT_TRUE(node->is_bound());
  ASSERT_EQ(1u, node_manager->driver_host().pending_process_koid_callbacks_count());

  bool got_updates = false;
  provider->Get().Then([&got_updates](auto& result) {
    if (result.is_ok()) {
      got_updates = true;
    }
  });
  RunLoopUntilIdle();
  EXPECT_FALSE(got_updates);

  // Shut down the node before GetProcessKoidAsync resolves: neither an unmatched RemoveDriver
  // during FinishShutdown nor a late AddDriver after shutdown may be emitted.
  node->Remove(driver_manager::RemovalSet::kAll, nullptr);
  RunLoopUntilIdle();
  ASSERT_EQ(driver_manager::NodeState::kDestroyed, node->GetNodeState());
  EXPECT_FALSE(got_updates);

  node_manager->driver_host().CompletePendingProcessKoid(zx::ok(4242));
  RunLoopUntilIdle();
  EXPECT_FALSE(got_updates);
}

TEST_F(Dfv2NodeTest, RequestStartComponentAlreadyStartedDoesNotQuarantine) {
  node_manager->driver_host().set_defer_start(true);
  auto node = CreateNode("already_started_node");

  // Attach the component controller while unbound and initiate a pending bind before
  // Runner::Start arrives. Component Manager returning kInstanceAlreadyStarted (e.g., because an
  // external client started the component) must not fail the pending bind or quarantine the node.
  std::optional<zx_status_t> bind_status;
  auto device_controller = StartPendingBind(node, bind_status);

  node_manager->set_start_error(fuchsia_component::Error::kInstanceAlreadyStarted);
  ASSERT_NO_FATAL_FAILURE(RequestStartComponentForTest(node, {}, 0));

  EXPECT_EQ(1, node_manager->start_calls());
  EXPECT_FALSE(bind_status.has_value());
  EXPECT_FALSE(node->quarantined());
  EXPECT_EQ(driver_manager::NodeState::kRunning, node->GetNodeState());

  // The external driver start arriving via Runner::Start should still complete cleanly.
  StartTestDriver(node);
  ASSERT_TRUE(node->HasDriverComponent());
  node_manager->driver_host().CompletePendingStart("already_started_node", zx::ok());
  RunLoopUntilIdle();
  EXPECT_TRUE(node->HasDriverComponent());
  EXPECT_FALSE(node->quarantined());
  EXPECT_EQ(driver_manager::NodeState::kRunning, node->GetNodeState());
  ASSERT_TRUE(bind_status.has_value());
  EXPECT_EQ(ZX_OK, *bind_status);

  device_controller = {};
  RunLoopUntilIdle();
  node_manager->set_bind_to_url_handler(nullptr);
}

TEST_F(Dfv2NodeTest, RequestStartComponentErrorFailsPendingBind) {
  auto node = CreateNode("start_error_node");
  std::optional<zx_status_t> bind_status;
  auto device_controller = StartPendingBind(node, bind_status);

  node_manager->set_start_error(fuchsia_component::Error::kInstanceCannotStart);
  ASSERT_NO_FATAL_FAILURE(RequestStartComponentForTest(node, {}, 0));

  EXPECT_EQ(1, node_manager->start_calls());
  EXPECT_FALSE(node->HasDriverComponent());
  EXPECT_FALSE(node->quarantined());
  ASSERT_TRUE(bind_status.has_value());
  EXPECT_EQ(ZX_ERR_INTERNAL, *bind_status);

  device_controller = {};
  RunLoopUntilIdle();
  node_manager->set_bind_to_url_handler(nullptr);
}

TEST_F(Dfv2NodeTest, CompleteBindErrorWhenAlreadyQuarantinedDoesNotCrash) {
  auto node = CreateNode("double_quarantine_node");
  StartTestDriver(node);
  ASSERT_TRUE(node->HasDriverComponent());

  // First failed bind quarantines the node; FinishQuarantine() resets NodeState back to kRunning
  // while leaving state_ as Quarantined.
  node->CompleteBind(zx::error(ZX_ERR_INTERNAL));
  RunLoopUntilIdle();
  ASSERT_TRUE(node->quarantined());
  ASSERT_EQ(driver_manager::NodeState::kRunning, node->GetNodeState());

  // A duplicate failed bind completion must neither assert in QuarantineNode() nor reset state_
  // back to Unbound.
  node->CompleteBind(zx::error(ZX_ERR_INTERNAL));
  RunLoopUntilIdle();
  EXPECT_TRUE(node->quarantined());
  EXPECT_FALSE(node->HasDriverComponent());
  EXPECT_EQ(driver_manager::NodeState::kRunning, node->GetNodeState());
}

TEST_F(Dfv2NodeTest, RegisterDependencyTokenFailurePreservesPowerTokenAcrossRestart) {
  node_manager->set_suspend_enabled(true);
  auto node = CreateNode("reg_fail");

  node_manager->set_create_power_element_error(ZX_ERR_INTERNAL);
  auto res1 = StartTestDriverWithResult(node, {.suspend_enabled = true});
  ASSERT_TRUE(res1.has_value());
  EXPECT_EQ(ZX_ERR_INTERNAL, res1->status_value());
  EXPECT_FALSE(node->HasActivePowerElement());
  EXPECT_TRUE(node->DuplicatePowerToken().is_valid());

  // Clearing the error and starting again must succeed without asserting on an invalid token.
  node_manager->set_create_power_element_error(std::nullopt);
  auto res2 = StartTestDriverWithResult(node, {.suspend_enabled = true});
  ASSERT_TRUE(res2.has_value());
  EXPECT_EQ(ZX_OK, res2->status_value());
  EXPECT_TRUE(node->HasActivePowerElement());
}

TEST_F(Dfv2NodeTest, CompleteBindResetsPowerHandlesOnClosedDriverChannelAndStoppedState) {
  node_manager->set_suspend_enabled(true);
  node_manager->driver_host().set_defer_start(true);

  // Case 1: driver host channel closes during binding with host_restart_on_crash=true
  // (!driver_component->driver branch in CompleteBind). Setting a ComponentController keeps
  // FinishRestart asynchronous so CompleteBind's own ResetPowerHandles() is verified directly.
  auto node1 = CreateNode("closed_during_bind");
  StartTestDriver(node1, {.host_restart_on_crash = true, .suspend_enabled = true});

  ASSERT_TRUE(node_manager->last_initial_lease().has_value());
  zx::eventpair sys_peer1 = std::move(*node_manager->last_initial_lease());

  // Close the driver channel before DriverHost::Start replies ok.
  node_manager->CloseDriverForNode("closed_during_bind", ZX_ERR_PEER_CLOSED);
  RunLoopUntilIdle();
  EXPECT_FALSE(IsPeerClosed(sys_peer1));

  // CompleteBind synchronously resets power handles before FinishRestart can run.
  node_manager->driver_host().CompletePendingStarts(zx::ok());

  EXPECT_FALSE(node1->HasActivePowerElement());
  EXPECT_TRUE(IsPeerClosed(sys_peer1));
  RunLoopUntilIdle();

  // Case 2: runner ComponentController closes while DriverHost::Start is pending, transitioning
  // driver_component->state to DriverState::kStopped while the driver channel stays open.
  auto node2 = CreateNode("stopped_during_bind");
  auto cc_endpoints2 = fidl::Endpoints<fuchsia_component_runner::ComponentController>::Create();
  {
    fidl::Arena arena;
    node2->StartDriver(fidl::ToWire(arena, MakeComponentStartInfo()),
                       std::move(cc_endpoints2.server),
                       [node2](zx::result<> result) { node2->CompleteBind(result); });
    RunLoopUntilIdle();
  }

  ASSERT_TRUE(node_manager->last_initial_lease().has_value());
  zx::eventpair sys_peer2 = std::move(*node_manager->last_initial_lease());

  // Close the runner ComponentController channel so driver_component->state becomes kStopped while
  // the node remains blocked in kWaitingOnDriver (driver channel still open in FakeDriverHost).
  cc_endpoints2.client.reset();
  RunLoopUntilIdle();
  EXPECT_FALSE(IsPeerClosed(sys_peer2));

  node_manager->driver_host().CompletePendingStarts(zx::ok());

  EXPECT_FALSE(node2->HasActivePowerElement());
  EXPECT_TRUE(IsPeerClosed(sys_peer2));
  node_manager->CloseDriverForNode("stopped_during_bind", ZX_OK);
  RunLoopUntilIdle();
}

TEST_F(Dfv2NodeTest, StaleStartCallbacksDoNotCorruptOrQuarantineRestartedDriver) {
  node_manager->set_suspend_enabled(true);

  // 1. Stale Attempt 1 callback arrives while Attempt 2 is still in Starting: Attempt 1 must be
  //    ignored without starting a driver or clobbering Attempt 2's handles/leases.
  auto node1 = CreateNode("stale_while_starting");
  node_manager->set_defer_power_element_creation(true);
  EXPECT_FALSE(StartTestDriverWithResult(node1, {.suspend_enabled = true}).has_value());
  EXPECT_FALSE(StartTestDriverWithResult(node1, {.suspend_enabled = true}).has_value());
  ASSERT_EQ(2, node_manager->create_power_element_calls());
  ASSERT_TRUE(node_manager->last_initial_lease().has_value());
  zx::eventpair attempt2_lease_peer = std::move(*node_manager->last_initial_lease());

  // Fire Attempt 1's stale callback first.
  node_manager->RunFirstPendingPowerElementCallback();
  RunLoopUntilIdle();
  EXPECT_EQ(0, node_manager->driver_host().start_calls());
  EXPECT_FALSE(node1->quarantined());
  EXPECT_FALSE(IsPeerClosed(attempt2_lease_peer));

  // Firing Attempt 2's callback starts the driver cleanly.
  node_manager->RunPendingPowerElementCallbacks();
  RunLoopUntilIdle();
  EXPECT_EQ(1, node_manager->driver_host().start_calls());
  EXPECT_TRUE(node1->is_bound());
  EXPECT_TRUE(node1->HasActivePowerElement());
  EXPECT_FALSE(node1->quarantined());

  // 2. Stale Attempt 1 callback arrives after Attempt 2 is already bound: Attempt 2 must stay
  //    bound with its power handles intact and must not be quarantined.
  auto node2 = CreateNode("stale_after_bound");
  node_manager->set_defer_power_element_creation(true);
  EXPECT_FALSE(StartTestDriverWithResult(node2, {.suspend_enabled = true}).has_value());

  node_manager->set_defer_power_element_creation(false);
  auto res2 = StartTestDriverWithResult(node2, {.suspend_enabled = true});
  ASSERT_TRUE(res2.has_value());
  ASSERT_EQ(ZX_OK, res2->status_value());
  ASSERT_TRUE(node_manager->last_initial_lease().has_value());
  zx::eventpair live_lease_peer = std::move(*node_manager->last_initial_lease());
  ASSERT_EQ(2, node_manager->driver_host().start_calls());

  // Fire Attempt 1's stale callback while Attempt 2 is live.
  node_manager->RunPendingPowerElementCallbacks();
  RunLoopUntilIdle();
  EXPECT_EQ(2, node_manager->driver_host().start_calls());
  EXPECT_TRUE(node2->is_bound());
  EXPECT_TRUE(node2->HasActivePowerElement());
  EXPECT_FALSE(node2->quarantined());
  EXPECT_FALSE(IsPeerClosed(live_lease_peer));

  driver_manager::BindManager bind_manager(nullptr, node_manager.get(), dispatcher());

  // 3a. No replacement (RestartNodeWithRematch matches 0 drivers): FinishRestart must flush
  //     Attempt 1's BootupTracker entry so bootup completes instead of hanging forever.
  {
    auto tracker = TestBootupTracker::Create(&bind_manager, dispatcher());
    auto node = CreateNode("stale_no_replacement_rematch");
    node_manager->set_defer_power_element_creation(true);
    StartViaComponentRunner(node, tracker);
    RunLoopUntilIdle();
    EXPECT_FALSE(tracker->CheckBootupDone());

    std::optional<zx::result<>> rematch_result;
    node->RestartNodeWithRematch("no-match", [&](zx::result<> res) { rematch_result = res; });
    RunLoopUntilIdle();
    ASSERT_TRUE(rematch_result.has_value());
    EXPECT_EQ(ZX_ERR_NOT_FOUND, rematch_result->status_value());

    // Attempt 1's stale callback arrives and is ignored; BootupTracker must complete.
    node_manager->RunPendingPowerElementCallbacks();
    RunLoopUntilIdle();
    EXPECT_TRUE(tracker->CheckBootupDone());
    EXPECT_FALSE(node->is_bound());
    EXPECT_FALSE(node->quarantined());
  }

  // 3b. No replacement (RestartNode where NodeManager::StartDriver returns an error):
  //     FinishRestart must likewise flush Attempt 1's BootupTracker entry.
  {
    auto tracker = TestBootupTracker::Create(&bind_manager, dispatcher());
    auto node = CreateNode("stale_no_replacement_start_err");
    node_manager->set_defer_power_element_creation(true);
    node_manager->set_start_driver_handler(nullptr);
    StartViaComponentRunner(node, tracker);
    RunLoopUntilIdle();
    EXPECT_FALSE(tracker->CheckBootupDone());

    node->RestartNode();
    RunLoopUntilIdle();

    node_manager->RunPendingPowerElementCallbacks();
    RunLoopUntilIdle();
    EXPECT_TRUE(tracker->CheckBootupDone());
    EXPECT_FALSE(node->is_bound());
    EXPECT_FALSE(node->quarantined());
  }

  // 4. Replacement in flight: FinishRestart flushes Attempt 1 before Attempt 2 registers its own
  //    moniker entry; Attempt 1's stale callback must not erase Attempt 2's live entry.
  {
    auto tracker = TestBootupTracker::Create(&bind_manager, dispatcher());
    auto node = CreateNode("stale_replacement_in_flight");
    node_manager->set_defer_power_element_creation(true);
    node_manager->set_start_driver_handler(
        [&](driver_manager::Node& target, std::string_view url,
            fuchsia_driver_framework::DriverPackageType) -> zx::result<> {
          StartViaComponentRunner(target.shared_from_this(), tracker, url);
          return zx::ok();
        });
    StartViaComponentRunner(node, tracker);
    RunLoopUntilIdle();

    node->RestartNode();
    RunLoopUntilIdle();

    // Fire Attempt 1's stale callback while Attempt 2 is still parked: bootup must NOT complete.
    node_manager->RunFirstPendingPowerElementCallback();
    RunLoopUntilIdle();
    EXPECT_FALSE(tracker->CheckBootupDone());

    // Completing Attempt 2 completes bootup cleanly.
    node_manager->RunPendingPowerElementCallbacks();
    RunLoopUntilIdle();
    EXPECT_TRUE(tracker->CheckBootupDone());
    EXPECT_TRUE(node->is_bound());
    EXPECT_FALSE(node->quarantined());
    node_manager->set_start_driver_handler(nullptr);
  }

  // 5. Replacement already finished: Attempt 2 completes bootup before Attempt 1's stale callback
  //    arrives; Attempt 1 leaves Attempt 2 bound and BootupTracker complete.
  {
    auto tracker = TestBootupTracker::Create(&bind_manager, dispatcher());
    auto node = CreateNode("stale_replacement_finished");
    node_manager->set_defer_power_element_creation(true);
    node_manager->set_start_driver_handler(
        [&](driver_manager::Node& target, std::string_view url,
            fuchsia_driver_framework::DriverPackageType) -> zx::result<> {
          node_manager->set_defer_power_element_creation(false);
          StartViaComponentRunner(target.shared_from_this(), tracker, url);
          return zx::ok();
        });
    StartViaComponentRunner(node, tracker);
    RunLoopUntilIdle();

    node->RestartNode();
    RunLoopUntilIdle();
    EXPECT_TRUE(tracker->CheckBootupDone());
    EXPECT_TRUE(node->is_bound());

    node_manager->RunPendingPowerElementCallbacks();
    RunLoopUntilIdle();
    EXPECT_TRUE(node->is_bound());
    EXPECT_TRUE(node->HasActivePowerElement());
    EXPECT_FALSE(node->quarantined());
    node_manager->set_start_driver_handler(nullptr);
  }

  // 6. Node removal while StartDriver is parked: FinishShutdown must flush BootupTracker
  //    immediately so (a) bootup does not wedge if the cancelled callback never runs, and (b)
  //    after the removed node is destroyed and a replacement child with the same moniker starts,
  //    the old node's late callback cannot erase the replacement's live BootupTracker entry.
  {
    auto tracker = TestBootupTracker::Create(&bind_manager, dispatcher());
    auto parent = CreateNode("removal_parent");
    auto child1 = CreateNode("reused_moniker", parent);
    const std::string moniker = child1->MakeComponentMoniker();
    node_manager->set_defer_power_element_creation(true);
    StartViaComponentRunner(child1, tracker);
    RunLoopUntilIdle();
    EXPECT_FALSE(tracker->CheckBootupDone());

    // Removing child1 flushes its BootupTracker entry synchronously in FinishShutdown.
    child1->Remove(driver_manager::RemovalSet::kAll, nullptr);
    RunLoopUntilIdle();
    child1.reset();

    // Add a replacement child with the exact same moniker before child1's parked callback runs.
    auto child2 = CreateNode("reused_moniker", parent);
    ASSERT_EQ(moniker, child2->MakeComponentMoniker());
    StartViaComponentRunner(child2, tracker);
    RunLoopUntilIdle();

    // Firing child1's stale callback after child1 is destroyed must NOT erase child2's entry.
    node_manager->RunFirstPendingPowerElementCallback();
    RunLoopUntilIdle();
    EXPECT_FALSE(tracker->CheckBootupDone());

    // Completing child2's callback completes bootup cleanly.
    node_manager->RunPendingPowerElementCallbacks();
    RunLoopUntilIdle();
    EXPECT_TRUE(tracker->CheckBootupDone());
    EXPECT_TRUE(child2->is_bound());
  }

  // 7. Overlapping OnComponentStarted(error) while Attempt 1 is parked: must bump
  //    start_generation_ so Attempt 1's late callback is ignored instead of re-quarantining an
  //    already-quarantined node, and must notify BootupTracker before CompleteBind so a
  //    synchronous retry registered from pending_bind_completer_ is preserved.
  {
    auto tracker = TestBootupTracker::Create(&bind_manager, dispatcher());
    auto node = CreateNode("stale_overlap_error");
    const std::string moniker = node->MakeComponentMoniker();
    node_manager->set_defer_power_element_creation(true);
    StartViaComponentRunner(node, tracker);
    RunLoopUntilIdle();

    // Overlapping second start fails before StartDriver.
    tracker->NotifyNewStartRequest(moniker, "fuchsia-boot:///#meta/test-driver.cm", node);
    node->OnComponentStarted(tracker, moniker, zx::error(ZX_ERR_INTERNAL));
    RunLoopUntilIdle();
    EXPECT_TRUE(node->quarantined());
    EXPECT_TRUE(tracker->CheckBootupDone());

    // Attempt 1's parked callback must be ignored (no ZX_ASSERT crash in QuarantineNode).
    node_manager->RunPendingPowerElementCallbacks();
    RunLoopUntilIdle();
    EXPECT_TRUE(node->quarantined());
  }

  // 7b. OnComponentStarted(error) notifies BootupTracker before CompleteBind so a synchronous
  //     retry triggered from pending_bind_completer_ keeps its newly registered moniker entry.
  {
    auto tracker = TestBootupTracker::Create(&bind_manager, dispatcher());
    auto node = CreateNode("error_notify_order");
    const std::string moniker = node->MakeComponentMoniker();
    node_manager->set_defer_power_element_creation(true);
    StartViaComponentRunner(node, tracker);
    RunLoopUntilIdle();

    // Trigger RestartNodeWithRematch so pending_bind_completer_ is armed; BindToUrl invokes
    // OnComponentStarted(error) whose CompleteBind fires the completer synchronously.
    node_manager->set_bind_to_url_handler([&](driver_manager::Node& target, std::string_view,
                                              std::shared_ptr<driver_manager::BindResultTracker>) {
      tracker->NotifyNewStartRequest(moniker, "fuchsia-boot:///#meta/test-driver.cm",
                                     target.shared_from_this());
      target.OnComponentStarted(tracker, moniker, zx::error(ZX_ERR_INTERNAL));
    });

    bool completer_ran = false;
    node->RestartNodeWithRematch("retry-err", [&](zx::result<> res) {
      completer_ran = true;
      EXPECT_EQ(ZX_ERR_INTERNAL, res.status_value());
      // Simulate a synchronous retry registering a fresh start request for the same moniker.
      tracker->NotifyNewStartRequest(moniker, "fuchsia-boot:///#meta/retry.cm", node);
    });
    RunLoopUntilIdle();
    EXPECT_TRUE(completer_ran);

    // The retry's moniker entry must still be live (not erased after CompleteBind returned).
    EXPECT_FALSE(tracker->CheckBootupDone());

    node_manager->RunPendingPowerElementCallbacks();
    RunLoopUntilIdle();
    tracker->NotifyStartComplete(moniker, node);
    EXPECT_TRUE(tracker->CheckBootupDone());
    node_manager->set_bind_to_url_handler(nullptr);
  }
}

TEST_F(Dfv2NodeTest, StaleRequestStartComponentFailureDoesNotCorruptActiveStart) {
  driver_manager::BindManager bind_manager(nullptr, node_manager.get(), dispatcher());
  node_manager->set_defer_component_start(true);

  // 1. A late Controller::Start failure after a newer start attempt has already bound a driver
  //    must be ignored instead of quarantining the active driver.
  {
    auto tracker = TestBootupTracker::Create(&bind_manager, dispatcher());
    auto node = CreateNode("stale_request_start_bound");
    AttachComponentController(node);

    ASSERT_NO_FATAL_FAILURE(RequestStartComponentForTest(node, tracker));
    ASSERT_EQ(1u, node_manager->pending_component_starts_count());

    auto start_res = StartTestDriverWithResult(node);
    ASSERT_TRUE(start_res.has_value());
    ASSERT_EQ(ZX_OK, start_res->status_value());
    ASSERT_TRUE(node->is_bound());
    ASSERT_FALSE(node->quarantined());

    node_manager->ReplyFirstComponentStartError(fuchsia_component::Error::kInternal);
    RunLoopUntilIdle();
    EXPECT_TRUE(node->is_bound());
    EXPECT_FALSE(node->quarantined());
  }

  // 2. A Controller::Start failure on the current generation still notifies BootupTracker.
  {
    auto tracker = TestBootupTracker::Create(&bind_manager, dispatcher());
    auto node = CreateNode("request_start_error_current");
    AttachComponentController(node);
    tracker->NotifyNewStartRequest(node->MakeComponentMoniker(),
                                   "fuchsia-boot:///#meta/test-driver.cm", node);

    ASSERT_NO_FATAL_FAILURE(RequestStartComponentForTest(node, tracker));
    ASSERT_EQ(1u, node_manager->pending_component_starts_count());
    EXPECT_FALSE(tracker->CheckBootupDone());

    node_manager->ReplyFirstComponentStartError(fuchsia_component::Error::kInternal);
    RunLoopUntilIdle();
    EXPECT_TRUE(tracker->CheckBootupDone());
  }

  // 3. When a second RequestStartComponent supersedes an in-flight first request, the first
  //    request's error reply must not erase the second request's BootupTracker entry.
  {
    auto tracker = TestBootupTracker::Create(&bind_manager, dispatcher());
    auto node = CreateNode("stale_request_start_overlap");
    AttachComponentController(node);
    const std::string moniker = node->MakeComponentMoniker();
    tracker->NotifyNewStartRequest(moniker, "fuchsia-boot:///#meta/attempt1.cm", node);
    ASSERT_NO_FATAL_FAILURE(RequestStartComponentForTest(node, tracker));

    tracker->NotifyNewStartRequest(moniker, "fuchsia-boot:///#meta/attempt2.cm", node);
    ASSERT_NO_FATAL_FAILURE(RequestStartComponentForTest(node, tracker));
    ASSERT_EQ(2u, node_manager->pending_component_starts_count());

    // First attempt's stale error is ignored; attempt 2 remains tracked.
    node_manager->ReplyFirstComponentStartError(fuchsia_component::Error::kInternal);
    RunLoopUntilIdle();
    EXPECT_FALSE(tracker->CheckBootupDone());

    // Second attempt's error matches the active generation and completes bootup.
    node_manager->ReplyFirstComponentStartError(fuchsia_component::Error::kInternal);
    RunLoopUntilIdle();
    EXPECT_TRUE(tracker->CheckBootupDone());
  }

  // 4. A late RequestStartComponent (e.g. from a delayed PrepareDictionary or CreateChild
  //    callback) arriving while a newer StartDriver is parked in Starting or already bound in
  //    DriverComponent must not bump start_generation_ or send a redundant Controller::Start, so
  //    the live StartDriver completion (BootupTracker and pending_bind_completer_) and any
  //    in-flight start_generation() consumer stay valid.
  {
    node_manager->set_suspend_enabled(true);
    node_manager->set_defer_power_element_creation(true);

    auto tracker = TestBootupTracker::Create(&bind_manager, dispatcher());
    auto node = CreateNode("late_request_start_while_live");
    AttachComponentController(node);
    const std::string moniker = node->MakeComponentMoniker();

    node_manager->set_bind_to_url_handler(
        [&](driver_manager::Node& target, std::string_view,
            std::shared_ptr<driver_manager::BindResultTracker> result_tracker) {
          result_tracker->ReportSuccessfulBind(moniker, "fuchsia-boot:///#meta/attempt2.cm");
          StartViaComponentRunner(target.shared_from_this(), tracker,
                                  "fuchsia-boot:///#meta/attempt2.cm");
        });

    auto device_controller = ConnectToDeviceController(node);
    std::optional<zx_status_t> bind_status;
    device_controller->Bind("attempt2")
        .ThenExactlyOnce([&](fidl::WireUnownedResult<fuchsia_device::Controller::Bind>& result) {
          ASSERT_TRUE(result.ok());
          bind_status = result->is_ok() ? ZX_OK : result->error_value();
        });
    RunLoopUntilIdle();
    ASSERT_FALSE(node->is_bound());
    ASSERT_FALSE(bind_status.has_value());
    const uint64_t live_generation = node->start_generation();
    EXPECT_FALSE(tracker->CheckBootupDone());

    // Late RequestStartComponent while Attempt 2 is parked in Starting: must neither bump
    // start_generation_ nor clear Attempt 2's active BootupTracker entry while
    // pending_start_bootup_notify_ is armed.
    ASSERT_NO_FATAL_FAILURE(RequestStartComponentForTest(node, tracker));
    EXPECT_EQ(live_generation, node->start_generation());
    EXPECT_EQ(0u, node_manager->pending_component_starts_count());
    EXPECT_FALSE(tracker->CheckBootupDone());

    // Attempt 2's live StartDriver completion binds the node, runs pending_bind_completer_, and
    // notifies BootupTracker.
    node_manager->RunPendingPowerElementCallbacks();
    RunLoopUntilIdle();
    EXPECT_TRUE(node->is_bound());
    EXPECT_FALSE(node->quarantined());
    ASSERT_TRUE(bind_status.has_value());
    EXPECT_EQ(ZX_OK, *bind_status);
    EXPECT_TRUE(tracker->CheckBootupDone());

    // Late MatchDriver completing after Attempt 2 already bound re-inserts `moniker` into
    // BootupTracker before reaching RequestStartComponent. Because pending_start_bootup_notify_
    // was already consumed, the early return must flush BootupTracker while still leaving
    // start_generation_ and the bound driver intact.
    auto late_tracker = TestBootupTracker::Create(&bind_manager, dispatcher());
    late_tracker->NotifyNewStartRequest(moniker, "fuchsia-boot:///#meta/late-match.cm", node);
    ASSERT_FALSE(late_tracker->CheckBootupDone());

    ASSERT_NO_FATAL_FAILURE(RequestStartComponentForTest(node, late_tracker));
    EXPECT_EQ(live_generation, node->start_generation());
    EXPECT_EQ(0u, node_manager->pending_component_starts_count());
    EXPECT_TRUE(node->is_bound());
    EXPECT_FALSE(node->quarantined());
    EXPECT_TRUE(late_tracker->CheckBootupDone());

    device_controller = {};
    RunLoopUntilIdle();
    node_manager->set_bind_to_url_handler(nullptr);
    node_manager->set_defer_power_element_creation(false);
    node_manager->set_suspend_enabled(false);
  }

  // 5. A late RequestStartComponent arriving after the component controller has been torn down
  //    must return cleanly without dereferencing an invalid client and flush BootupTracker.
  {
    auto tracker = TestBootupTracker::Create(&bind_manager, dispatcher());
    auto node = CreateNode("unbound_without_controller");
    const std::string moniker = node->MakeComponentMoniker();
    tracker->NotifyNewStartRequest(moniker, "fuchsia-boot:///#meta/test-driver.cm", node);
    ASSERT_FALSE(tracker->CheckBootupDone());

    ASSERT_NO_FATAL_FAILURE(RequestStartComponentForTest(node, tracker));
    EXPECT_EQ(0u, node_manager->pending_component_starts_count());
    EXPECT_TRUE(tracker->CheckBootupDone());
  }

  node_manager->set_defer_component_start(false);
}
