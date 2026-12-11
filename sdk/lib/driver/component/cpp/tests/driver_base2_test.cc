// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/async/cpp/irq.h>
#include <lib/async/cpp/task.h>
#include <lib/driver/component/cpp/driver_base2.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/driver/testing/cpp/driver_runtime.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/driver/testing/cpp/minimal_compat_environment.h>
#include <lib/fdf/cpp/wake_vector.h>
#include <lib/fit/defer.h>
#include <lib/inspect/cpp/reader.h>
#include <lib/zx/interrupt.h>

#include <gtest/gtest.h>

namespace {

class TestDriver2 : public fdf::DriverBase2 {
 public:
  TestDriver2() : fdf::DriverBase2("test_driver2") { dispatcher_in_constructor_ = dispatcher(); }

  zx::result<> Start(fdf::DriverContext context) override { return zx::ok(); }

  async_dispatcher_t* dispatcher_in_constructor() const { return dispatcher_in_constructor_; }

 private:
  async_dispatcher_t* dispatcher_in_constructor_ = nullptr;
};

TEST(DriverBase2Test, DispatcherInConstructor) {
  fdf_testing::DriverRuntime runtime;

  EXPECT_NE(nullptr, fdf_dispatcher_get_current_dispatcher());

  TestDriver2 driver;
  EXPECT_NE(nullptr, driver.dispatcher_in_constructor());
  EXPECT_EQ(fdf_dispatcher_get_async_dispatcher(fdf_dispatcher_get_current_dispatcher()),
            driver.dispatcher_in_constructor());
}

// A driver started by hand (without the driver test fixtures). The peers of the node and outgoing
// directory are kept open for the lifetime of the driver. The namespace's /svc is closed before the
// logger is created, so the driver gets a no-op logger, which is enough to tell instances apart.
class LoggingTestDriver2 : public fdf::DriverBase2 {
 public:
  LoggingTestDriver2() : fdf::DriverBase2("logging_test_driver2") {}

  // Initializes the driver as the driver host would before calling Start.
  void Init() {
    auto [node_client, node_server] = fidl::Endpoints<fuchsia_driver_framework::Node>::Create();
    auto [svc_client, svc_server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
    auto [outgoing_client, outgoing_server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
    node_ = std::move(node_server);
    outgoing_ = std::move(outgoing_client);

    std::vector<fuchsia_component_runner::ComponentNamespaceEntry> incoming;
    incoming.emplace_back(fuchsia_component_runner::ComponentNamespaceEntry{{
        .path = "/svc",
        .directory = std::move(svc_client),
    }});
    fuchsia_driver_framework::DriverStartArgs args;
    args.node(std::move(node_client));
    args.incoming(std::move(incoming));
    args.outgoing_dir(std::move(outgoing_server));

    fdf::DriverContext context(std::move(args));
    // As in LoggerTest.CreateNoLogSink: with /svc closed, connecting to LogSink fails at once
    // instead of waiting for a server.
    svc_server.TakeChannel().reset();
    DriverBaseInternalInit(
        context, fdf::UnownedSynchronizedDispatcher(fdf_dispatcher_get_current_dispatcher()));
  }

 private:
  fidl::ServerEnd<fuchsia_driver_framework::Node> node_;
  fidl::ClientEnd<fuchsia_io::Directory> outgoing_;
};

// Several instances of one driver colocated in a driver host share the global logger that FDF_LOG
// uses. Destroying one instance must leave the global set to a live sibling's logger rather than
// clearing it, or the siblings' next FDF_LOG asserts.
TEST(DriverBase2Test, ColocatedInstancesKeepGlobalLogger) {
  fdf_testing::DriverRuntime runtime;
  ASSERT_FALSE(fdf::Logger::HasGlobalInstance());

  auto first = std::make_unique<LoggingTestDriver2>();
  auto second = std::make_unique<LoggingTestDriver2>();
  auto third = std::make_unique<LoggingTestDriver2>();
  first->Init();
  second->Init();
  third->Init();
  // The most recently started instance's logger is the global one.
  EXPECT_EQ(fdf::Logger::GlobalInstance(), &third->logger());

  // Destroying an instance whose logger is not the global one leaves the global alone.
  first.reset();
  ASSERT_TRUE(fdf::Logger::HasGlobalInstance());
  EXPECT_EQ(fdf::Logger::GlobalInstance(), &third->logger());

  // Destroying the instance whose logger is the global one hands the global to a survivor.
  third.reset();
  ASSERT_TRUE(fdf::Logger::HasGlobalInstance());
  EXPECT_EQ(fdf::Logger::GlobalInstance(), &second->logger());
  FDF_LOG(INFO, "logging after a sibling was destroyed");

  // The last instance to go clears it.
  second.reset();
  EXPECT_FALSE(fdf::Logger::HasGlobalInstance());
}

// Destroying a DriverBase2 that was never initialized (and therefore never registered a logger)
// must not clear or replace an externally installed global logger.
TEST(DriverBase2Test, UninitializedDestructionPreservesExternalGlobalLogger) {
  fdf_testing::DriverRuntime runtime;
  ASSERT_FALSE(fdf::Logger::HasGlobalInstance());

  fdf::Logger external_logger;
  fdf::Logger::SetGlobalInstance(&external_logger);
  auto clear_global_logger = fit::defer([] { fdf::Logger::SetGlobalInstance(nullptr); });

  {
    LoggingTestDriver2 uninitialized;
    ASSERT_FALSE(uninitialized.has_logger());
  }

  ASSERT_TRUE(fdf::Logger::HasGlobalInstance());
  EXPECT_EQ(fdf::Logger::GlobalInstance(), &external_logger);
}

#if FUCHSIA_API_LEVEL_AT_LEAST(HEAD)
class TestProvideResourceDriver2 : public fdf::DriverBase2 {
 public:
  TestProvideResourceDriver2() : fdf::DriverBase2("test_driver2") {}

  static DriverRegistration GetDriverRegistration() {
    return FUCHSIA_DRIVER_REGISTRATION_V1(
        fdf_internal::DriverServer2<TestProvideResourceDriver2>::initialize,
        fdf_internal::DriverServer2<TestProvideResourceDriver2>::destroy);
  }

  zx::result<> Start(fdf::DriverContext context) override { return zx::ok(); }

  void CreateResourceSync() {
    auto result = ProvideResource("my_resource", {}, {});
    ASSERT_EQ(ZX_OK, result.status_value());
  }
};

struct ProvideResourceFixtureConfig final {
  using DriverType = TestProvideResourceDriver2;
  using EnvironmentType = fdf_testing::MinimalCompatEnvironment;
};

TEST(DriverBase2Test, ProvideResource) {
  fdf_testing::ForegroundDriverTest<ProvideResourceFixtureConfig> driver_test;
  ASSERT_EQ(ZX_OK, driver_test.StartDriver().status_value());
  driver_test.driver()->CreateResourceSync();
  ASSERT_EQ(ZX_OK, driver_test.StopDriver().status_value());
}

class TestPowerArgsDriver2 : public fdf::DriverBase2 {
 public:
  TestPowerArgsDriver2() : fdf::DriverBase2("test_power_args_driver2") {}

  static DriverRegistration GetDriverRegistration() {
    return FUCHSIA_DRIVER_REGISTRATION_V1(
        fdf_internal::DriverServer2<TestPowerArgsDriver2>::initialize,
        fdf_internal::DriverServer2<TestPowerArgsDriver2>::destroy);
  }

  zx::result<> Start(fdf::DriverContext context) override {
    has_power_args_ = context.has_power_args();
    runner_ = context.take_power_element_runner();
    second_runner_ = context.take_power_element_runner();
    token_ = context.power_element_token();
    return zx::ok();
  }

  bool has_power_args() const { return has_power_args_; }
  const std::optional<fidl::ServerEnd<fuchsia_power_broker::ElementRunner>>& runner() const {
    return runner_;
  }
  const std::optional<fidl::ServerEnd<fuchsia_power_broker::ElementRunner>>& second_runner() const {
    return second_runner_;
  }
  const std::optional<fuchsia_power_broker::DependencyToken>& token() const { return token_; }

 private:
  bool has_power_args_ = false;
  std::optional<fidl::ServerEnd<fuchsia_power_broker::ElementRunner>> runner_;
  std::optional<fidl::ServerEnd<fuchsia_power_broker::ElementRunner>> second_runner_;
  std::optional<fuchsia_power_broker::DependencyToken> token_;
};

struct PowerArgsFixtureConfig final {
  using DriverType = TestPowerArgsDriver2;
  using EnvironmentType = fdf_testing::MinimalCompatEnvironment;
};

TEST(DriverBase2Test, PowerElementArgsAbsent) {
  fdf_testing::ForegroundDriverTest<PowerArgsFixtureConfig> driver_test;
  ASSERT_EQ(ZX_OK, driver_test.StartDriver().status_value());
  EXPECT_FALSE(driver_test.driver()->has_power_args());
  EXPECT_FALSE(driver_test.driver()->runner().has_value());
  EXPECT_FALSE(driver_test.driver()->token().has_value());
  ASSERT_EQ(ZX_OK, driver_test.StopDriver().status_value());
}

TEST(DriverBase2Test, PowerElementArgsTokenOnly) {
  fdf_testing::ForegroundDriverTest<PowerArgsFixtureConfig> driver_test;
  ASSERT_EQ(ZX_OK, driver_test
                       .StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
                         zx::event token;
                         ASSERT_EQ(ZX_OK, zx::event::create(0, &token));
                         fuchsia_driver_framework::PowerElementArgs power_args;
                         power_args.token(std::move(token));
                         args.power_element_args(std::move(power_args));
                       })
                       .status_value());
  EXPECT_TRUE(driver_test.driver()->has_power_args());
  EXPECT_FALSE(driver_test.driver()->runner().has_value());
  ASSERT_TRUE(driver_test.driver()->token().has_value());
  EXPECT_TRUE(driver_test.driver()->token()->is_valid());
  ASSERT_EQ(ZX_OK, driver_test.StopDriver().status_value());
}

TEST(DriverBase2Test, PowerElementArgsRunnerOnly) {
  fdf_testing::ForegroundDriverTest<PowerArgsFixtureConfig> driver_test;
  ASSERT_EQ(ZX_OK, driver_test
                       .StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
                         auto [runner_client, runner_server] =
                             fidl::Endpoints<fuchsia_power_broker::ElementRunner>::Create();
                         fuchsia_driver_framework::PowerElementArgs power_args;
                         power_args.runner_server(std::move(runner_server));
                         args.power_element_args(std::move(power_args));
                       })
                       .status_value());
  EXPECT_TRUE(driver_test.driver()->has_power_args());
  ASSERT_TRUE(driver_test.driver()->runner().has_value());
  EXPECT_TRUE(driver_test.driver()->runner()->is_valid());
  EXPECT_FALSE(driver_test.driver()->second_runner().has_value());
  EXPECT_FALSE(driver_test.driver()->token().has_value());
  ASSERT_EQ(ZX_OK, driver_test.StopDriver().status_value());
}
#endif

TEST(DriverBase2Test, DefaultHealthCheckRepliesByLevel) {
  fdf_testing::DriverRuntime runtime;
  auto [client_end, server_end] = fdf::Endpoints<fuchsia_driver_framework::Driver>::Create();
  void* token =
      fdf_internal::DriverServer2<TestDriver2>::initialize(server_end.TakeChannel().release());
  ASSERT_NE(nullptr, token);

  fdf::WireClient<fuchsia_driver_framework::Driver> client(std::move(client_end),
                                                           fdf::Dispatcher::GetCurrent()->get());
  fdf::Arena arena('TEST');
  bool ping_called = false;
  client.buffer(arena)
      ->HealthCheck(fuchsia_driver_framework::wire::HealthCheckRequest::kPing)
      .Then([&ping_called](
                fdf::WireUnownedResult<fuchsia_driver_framework::Driver::HealthCheck>& result) {
        ASSERT_TRUE(result.ok());
        ASSERT_TRUE(result->is_ok());
        EXPECT_FALSE(result->value()->has_conditions());
        ping_called = true;
      });
  runtime.RunUntilIdle();
  EXPECT_TRUE(ping_called);

  bool fast_called = false;
  client.buffer(arena)
      ->HealthCheck(fuchsia_driver_framework::wire::HealthCheckRequest::kFast)
      .Then([&fast_called](
                fdf::WireUnownedResult<fuchsia_driver_framework::Driver::HealthCheck>& result) {
        ASSERT_TRUE(result.ok());
        ASSERT_TRUE(result->is_error());
        EXPECT_EQ(fuchsia_driver_framework::wire::HealthCheckError::kNotSupported,
                  result->error_value());
        fast_called = true;
      });
  runtime.RunUntilIdle();
  EXPECT_TRUE(fast_called);

  bool deep_called = false;
  client.buffer(arena)
      ->HealthCheck(fuchsia_driver_framework::wire::HealthCheckRequest::kDeep)
      .Then([&deep_called](
                fdf::WireUnownedResult<fuchsia_driver_framework::Driver::HealthCheck>& result) {
        ASSERT_TRUE(result.ok());
        ASSERT_TRUE(result->is_error());
        EXPECT_EQ(fuchsia_driver_framework::wire::HealthCheckError::kNotSupported,
                  result->error_value());
        deep_called = true;
      });
  runtime.RunUntilIdle();
  EXPECT_TRUE(deep_called);

  client = {};
  runtime.RunUntilIdle();
  fdf_internal::DriverServer2<TestDriver2>::destroy(token);
}

class CustomHealthCheckDriver2 : public fdf::DriverBase2 {
 public:
  CustomHealthCheckDriver2() : fdf::DriverBase2("custom_hc_driver2") {}

  zx::result<> Start(fdf::DriverContext context) override { return zx::ok(); }

  void HealthCheck(fuchsia_driver_framework::HealthCheckRequest request,
                   HealthCheckCompleter completer) override {
    if (request == fuchsia_driver_framework::HealthCheckRequest::kDeep) {
      // Intentionally drop completer without invoking it to test HealthCheckReplyGuard.
      return;
    }
    // Complete asynchronously on the driver dispatcher after HealthCheck returns.
    async::PostTask(dispatcher(), [completer = std::move(completer)]() mutable {
      completer(fit::ok(fuchsia_driver_framework::HealthCheckResponse{{
          .conditions = {{{{
              .status = fuchsia_driver_framework::HealthStatus::kUnhealthy,
              .reason_code = "ASYNC_DSI_UNLOCKED",
          }}}},
      }}));
    });
  }
};

TEST(DriverBase2Test, CustomHealthCheckAndDroppedCompleterGuard) {
  fdf_testing::DriverRuntime runtime;
  auto [client_end, server_end] = fdf::Endpoints<fuchsia_driver_framework::Driver>::Create();
  void* token = fdf_internal::DriverServer2<CustomHealthCheckDriver2>::initialize(
      server_end.TakeChannel().release());
  ASSERT_NE(nullptr, token);

  fdf::WireClient<fuchsia_driver_framework::Driver> client(std::move(client_end),
                                                           fdf::Dispatcher::GetCurrent()->get());
  fdf::Arena arena('TEST');

  bool fast_called = false;
  client.buffer(arena)
      ->HealthCheck(fuchsia_driver_framework::wire::HealthCheckRequest::kFast)
      .Then([&fast_called](
                fdf::WireUnownedResult<fuchsia_driver_framework::Driver::HealthCheck>& result) {
        ASSERT_TRUE(result.ok());
        ASSERT_TRUE(result->is_ok());
        ASSERT_TRUE(result->value()->has_conditions());
        ASSERT_EQ(1u, result->value()->conditions().size());
        EXPECT_EQ(fuchsia_driver_framework::wire::HealthStatus::kUnhealthy,
                  result->value()->conditions()[0].status());
        EXPECT_EQ("ASYNC_DSI_UNLOCKED", result->value()->conditions()[0].reason_code().get());
        fast_called = true;
      });
  runtime.RunUntilIdle();
  EXPECT_TRUE(fast_called);

  bool deep_called = false;
  client.buffer(arena)
      ->HealthCheck(fuchsia_driver_framework::wire::HealthCheckRequest::kDeep)
      .Then([&deep_called](
                fdf::WireUnownedResult<fuchsia_driver_framework::Driver::HealthCheck>& result) {
        ASSERT_TRUE(result.ok());
        ASSERT_TRUE(result->is_error());
        EXPECT_EQ(fuchsia_driver_framework::wire::HealthCheckError::kInternalError,
                  result->error_value());
        deep_called = true;
      });
  runtime.RunUntilIdle();
  EXPECT_TRUE(deep_called);

  client = {};
  runtime.RunUntilIdle();
  fdf_internal::DriverServer2<CustomHealthCheckDriver2>::destroy(token);
}

// The DriverServer2 serving the most recently initialized InspectHealthCheckDriver2. Tests use it
// to bind a second Driver channel so they can exercise the real Driver.HealthCheck dispatch path
// (including Inspect mirroring) while fdf_testing::ForegroundDriverTest manages the lifecycle.
void* g_inspect_hc_driver_server = nullptr;

class InspectHealthCheckDriver2 : public fdf::DriverBase2 {
 public:
  using Server = fdf_internal::DriverServer2<InspectHealthCheckDriver2>;

  InspectHealthCheckDriver2() : fdf::DriverBase2("inspect_hc_driver2") {}

  static DriverRegistration GetDriverRegistration() {
    return FUCHSIA_DRIVER_REGISTRATION_V1(Initialize, Destroy);
  }

  static void* Initialize(fdf_handle_t server_handle) {
    g_inspect_hc_driver_server = Server::initialize(server_handle);
    return g_inspect_hc_driver_server;
  }

  static void Destroy(void* token) {
    g_inspect_hc_driver_server = nullptr;
    Server::destroy(token);
  }

  zx::result<> Start(fdf::DriverContext context) override {
    component_inspector_.emplace(context.CreateInspector(this, inspector_));
    return zx::ok();
  }

  // PING replies OK, DEEP replies a detailed UNHEALTHY response, and FAST replies an error.
  void HealthCheck(fuchsia_driver_framework::HealthCheckRequest request,
                   HealthCheckCompleter completer) override {
    switch (request) {
      case fuchsia_driver_framework::HealthCheckRequest::kPing:
        completer(fit::ok(fuchsia_driver_framework::HealthCheckResponse{}));
        return;
      case fuchsia_driver_framework::HealthCheckRequest::kDeep:
        completer(fit::ok(fuchsia_driver_framework::HealthCheckResponse{{
            .diagnostics = std::vector<fuchsia_driver_framework::HealthDiagnosticItem>{
                {{.key = "pipe_state",
                  .value =
                      fuchsia_driver_framework::HealthDiagnosticValue::WithStringValue("stalled")}},
                {{.key = "drift_ns",
                  .value = fuchsia_driver_framework::HealthDiagnosticValue::WithIntValue(-42)}},
                {{.key = "vsync_count",
                  .value = fuchsia_driver_framework::HealthDiagnosticValue::WithUintValue(100u)}},
                {{.key = "panel_powered",
                  .value = fuchsia_driver_framework::HealthDiagnosticValue::WithBoolValue(true)}},
                {{.key = "last_vsync",
                  .value = fuchsia_driver_framework::HealthDiagnosticValue::WithTimestamp(
                      zx::time_boot(123456789))}},
            },
            .conditions = std::vector<fuchsia_driver_framework::HealthCondition>{
                {{
                    .status = fuchsia_driver_framework::HealthStatus::kUnhealthy,
                    .reason_code = "VSYNC_STALLED",
                    .message = "No VSYNC interrupt in 500ms",
                    .diagnostics = std::vector<fuchsia_driver_framework::HealthDiagnosticItem>{
                        {{.key = "stall_ms",
                          .value = fuchsia_driver_framework::HealthDiagnosticValue::WithUintValue(
                              500u)}},
                    },
                    .first_observed = zx::time_boot(1000),
                    .last_observed = zx::time_boot(2000),
                    .occurrence_count = 3,
                }},
                {{
                    .status = fuchsia_driver_framework::HealthStatus::kDegraded,
                    .reason_code = "TE_JITTER",
                }},
            },
        }}));
        return;
      default:
        completer(fit::error(fuchsia_driver_framework::HealthCheckError::kInternalError));
        return;
    }
  }

  const inspect::Inspector& inspector() const { return inspector_; }

 private:
  inspect::Inspector inspector_;
  std::optional<inspect::ComponentInspector> component_inspector_;
};

struct InspectHealthCheckFixtureConfig final {
  using DriverType = InspectHealthCheckDriver2;
  using EnvironmentType = fdf_testing::MinimalCompatEnvironment;
};

TEST(DriverBase2Test, HealthCheckMirroredToInspect) {
  fdf_testing::ForegroundDriverTest<InspectHealthCheckFixtureConfig> driver_test;
  ASSERT_EQ(ZX_OK, driver_test.StartDriver().status_value());

  auto* server = static_cast<InspectHealthCheckDriver2::Server*>(g_inspect_hc_driver_server);
  ASSERT_NE(nullptr, server);
  auto [client_end, server_end] = fdf::Endpoints<fuchsia_driver_framework::Driver>::Create();
  fdf::ServerBindingRef<fuchsia_driver_framework::Driver> binding =
      fdf::BindServer(fdf::Dispatcher::GetCurrent()->get(), std::move(server_end), server);
  fdf::WireClient<fuchsia_driver_framework::Driver> client(std::move(client_end),
                                                           fdf::Dispatcher::GetCurrent()->get());

  // Sends Driver.HealthCheck at `level` and returns whether the driver replied successfully.
  auto run_health_check = [&](fuchsia_driver_framework::wire::HealthCheckRequest level) {
    fdf::Arena arena('TEST');
    std::optional<bool> reply_ok;
    client.buffer(arena)->HealthCheck(level).Then(
        [&reply_ok](fdf::WireUnownedResult<fuchsia_driver_framework::Driver::HealthCheck>& result) {
          ASSERT_TRUE(result.ok());
          reply_ok = result->is_ok();
        });
    driver_test.runtime().RunUntilIdle();
    return reply_ok;
  };

  auto read_health_check_node = [&]() {
    auto hierarchy = inspect::ReadFromVmo(driver_test.driver()->inspector().DuplicateVmo());
    EXPECT_TRUE(hierarchy.is_ok());
    return std::move(hierarchy.value());
  };

  // Returns the string property `name` of the "driver_health_check" node, if present.
  auto read_string = [&](const std::string& name) -> std::optional<std::string> {
    auto hierarchy = read_health_check_node();
    const auto* hc_node = hierarchy.GetByPath({"driver_health_check"});
    if (hc_node == nullptr) {
      return std::nullopt;
    }
    const auto* prop = hc_node->node().get_property<inspect::StringPropertyValue>(name);
    if (prop == nullptr) {
      return std::nullopt;
    }
    return prop->value();
  };

  // 1. An error reply records status="ERROR", the error, and the level.
  EXPECT_EQ(std::optional(false),
            run_health_check(fuchsia_driver_framework::wire::HealthCheckRequest::kFast));
  EXPECT_EQ("ERROR", read_string("status"));
  EXPECT_EQ("INTERNAL_ERROR", read_string("error"));
  EXPECT_EQ("FAST", read_string("level"));

  // 2. A successful PING replaces the node with status="OK" and the level.
  EXPECT_EQ(std::optional(true),
            run_health_check(fuchsia_driver_framework::wire::HealthCheckRequest::kPing));
  EXPECT_EQ("OK", read_string("status"));
  EXPECT_EQ("PING", read_string("level"));
  EXPECT_EQ(std::nullopt, read_string("error"));

  // 3. A detailed reply replaces the node with status, whole-check diagnostics, and one child per
  //    condition under "conditions".
  EXPECT_EQ(std::optional(true),
            run_health_check(fuchsia_driver_framework::wire::HealthCheckRequest::kDeep));
  auto check_detailed_node = [&]() {
    auto hierarchy = read_health_check_node();
    const auto* hc_node = hierarchy.GetByPath({"driver_health_check"});
    ASSERT_NE(nullptr, hc_node);
    EXPECT_EQ("UNHEALTHY",
              hc_node->node().get_property<inspect::StringPropertyValue>("status")->value());

    const auto* diag_node = hierarchy.GetByPath({"driver_health_check", "diagnostics"});
    ASSERT_NE(nullptr, diag_node);
    EXPECT_EQ("stalled",
              diag_node->node().get_property<inspect::StringPropertyValue>("pipe_state")->value());
    EXPECT_EQ(-42, diag_node->node().get_property<inspect::IntPropertyValue>("drift_ns")->value());
    EXPECT_EQ(100u,
              diag_node->node().get_property<inspect::UintPropertyValue>("vsync_count")->value());
    EXPECT_EQ(true,
              diag_node->node().get_property<inspect::BoolPropertyValue>("panel_powered")->value());
    // Timestamp diagnostic values are recorded as int properties.
    EXPECT_EQ(123456789,
              diag_node->node().get_property<inspect::IntPropertyValue>("last_vsync")->value());

    const auto* vsync_node =
        hierarchy.GetByPath({"driver_health_check", "conditions", "VSYNC_STALLED"});
    ASSERT_NE(nullptr, vsync_node);
    EXPECT_EQ("UNHEALTHY",
              vsync_node->node().get_property<inspect::StringPropertyValue>("status")->value());
    EXPECT_EQ("No VSYNC interrupt in 500ms",
              vsync_node->node().get_property<inspect::StringPropertyValue>("message")->value());
    EXPECT_EQ(
        1000,
        vsync_node->node().get_property<inspect::IntPropertyValue>("first_observed")->value());
    EXPECT_EQ(2000,
              vsync_node->node().get_property<inspect::IntPropertyValue>("last_observed")->value());
    EXPECT_EQ(
        3u,
        vsync_node->node().get_property<inspect::UintPropertyValue>("occurrence_count")->value());
    const auto* vsync_diag =
        hierarchy.GetByPath({"driver_health_check", "conditions", "VSYNC_STALLED", "diagnostics"});
    ASSERT_NE(nullptr, vsync_diag);
    EXPECT_EQ(500u,
              vsync_diag->node().get_property<inspect::UintPropertyValue>("stall_ms")->value());

    const auto* jitter_node =
        hierarchy.GetByPath({"driver_health_check", "conditions", "TE_JITTER"});
    ASSERT_NE(nullptr, jitter_node);
    EXPECT_EQ("DEGRADED",
              jitter_node->node().get_property<inspect::StringPropertyValue>("status")->value());
    EXPECT_EQ(nullptr, jitter_node->node().get_property<inspect::StringPropertyValue>("message"));
    EXPECT_EQ(nullptr,
              jitter_node->node().get_property<inspect::IntPropertyValue>("first_observed"));
  };
  check_detailed_node();
  EXPECT_EQ("DEEP", read_string("level"));

  // 4. A later error reply replaces the recorded response.
  EXPECT_EQ(std::optional(false),
            run_health_check(fuchsia_driver_framework::wire::HealthCheckRequest::kFast));
  EXPECT_EQ("ERROR", read_string("status"));
  EXPECT_EQ("INTERNAL_ERROR", read_string("error"));
  EXPECT_EQ(nullptr, read_health_check_node().GetByPath({"driver_health_check", "conditions"}));
  EXPECT_EQ(nullptr, read_health_check_node().GetByPath({"driver_health_check", "diagnostics"}));

  client = {};
  binding.Unbind();
  driver_test.runtime().RunUntilIdle();
  ASSERT_EQ(ZX_OK, driver_test.StopDriver().status_value());
}

class HealthAlertEventHandler
    : public fdf::WireAsyncEventHandler<fuchsia_driver_framework::Driver> {
 public:
  void OnHealthAlert(
      fidl::WireEvent<fuchsia_driver_framework::Driver::OnHealthAlert>* event) override {
    alerts.push_back(fidl::ToNatural(event->alert));
  }

  void handle_unknown_event(
      fidl::UnknownEventMetadata<fuchsia_driver_framework::Driver> metadata) override {}

  std::vector<fuchsia_driver_framework::HealthAlert> alerts;
};

TEST(DriverBase2Test, ReportHealthAlertEmitsEventOverDriverChannel) {
  fdf_testing::DriverRuntime runtime;
  auto [client_end, server_end] = fdf::Endpoints<fuchsia_driver_framework::Driver>::Create();
  void* token =
      fdf_internal::DriverServer2<TestDriver2>::initialize(server_end.TakeChannel().release());
  ASSERT_NE(nullptr, token);

  HealthAlertEventHandler event_handler;
  fdf::WireClient<fuchsia_driver_framework::Driver> client(
      std::move(client_end), fdf::Dispatcher::GetCurrent()->get(), &event_handler);

  auto* server = static_cast<fdf_internal::DriverServer2<TestDriver2>*>(token);
  auto* driver = static_cast<TestDriver2*>(server->GetDriverBaseImpl());
  ASSERT_NE(nullptr, driver);

  driver->ReportHealthAlert(fuchsia_driver_framework::HealthAlert::WithSelfFault(
      fuchsia_driver_framework::HealthCheckResponse{{
          .conditions = {{{{
              .status = fuchsia_driver_framework::HealthStatus::kUnhealthy,
              .reason_code = "DMA_RING_STALLED",
              .message = "TX ring 0 made no progress for 500ms",
          }}}},
      }}));
  driver->ReportHealthAlert(fuchsia_driver_framework::HealthAlert::WithUpstreamNeighborFault(
      fuchsia_driver_framework::HealthCheckResponse{{
          .conditions = {{{{
              .status = fuchsia_driver_framework::HealthStatus::kDegraded,
              .reason_code = "UPSTREAM_CLOCK_MISSING",
          }}}},
      }}));

  runtime.RunUntilIdle();
  ASSERT_EQ(2u, event_handler.alerts.size());
  ASSERT_EQ(fuchsia_driver_framework::HealthAlert::Tag::kSelfFault,
            event_handler.alerts[0].Which());
  ASSERT_TRUE(event_handler.alerts[0].self_fault()->conditions().has_value());
  ASSERT_EQ(1u, event_handler.alerts[0].self_fault()->conditions()->size());
  EXPECT_EQ(fuchsia_driver_framework::HealthStatus::kUnhealthy,
            event_handler.alerts[0].self_fault()->conditions()->at(0).status());
  EXPECT_EQ("DMA_RING_STALLED",
            event_handler.alerts[0].self_fault()->conditions()->at(0).reason_code());

  ASSERT_EQ(fuchsia_driver_framework::HealthAlert::Tag::kUpstreamNeighborFault,
            event_handler.alerts[1].Which());
  ASSERT_TRUE(event_handler.alerts[1].upstream_neighbor_fault()->conditions().has_value());
  ASSERT_EQ(1u, event_handler.alerts[1].upstream_neighbor_fault()->conditions()->size());
  EXPECT_EQ("UPSTREAM_CLOCK_MISSING",
            event_handler.alerts[1].upstream_neighbor_fault()->conditions()->at(0).reason_code());

  // After Stop clears the alert sink, ReportHealthAlert is a safe no-op.
  fdf::Arena arena('STOP');
  ASSERT_TRUE(client.buffer(arena)->Stop().ok());
  runtime.RunUntilIdle();
  driver->ReportHealthAlert(fuchsia_driver_framework::HealthAlert::WithDownstreamNeighborFault(
      fuchsia_driver_framework::HealthCheckResponse{}));
  runtime.RunUntilIdle();
  EXPECT_EQ(2u, event_handler.alerts.size());

  client = {};
  runtime.RunUntilIdle();
  fdf_internal::DriverServer2<TestDriver2>::destroy(token);
}

TEST(DriverBase2Test, ReportHealthAlertSelfFaultMirroredToInspect) {
  fdf_testing::ForegroundDriverTest<InspectHealthCheckFixtureConfig> driver_test;
  ASSERT_EQ(ZX_OK, driver_test.StartDriver().status_value());

  // Reporting a neighbor fault does not overwrite the driver's own health_check Inspect node.
  driver_test.driver()->ReportHealthAlert(
      fuchsia_driver_framework::HealthAlert::WithUpstreamNeighborFault(
          fuchsia_driver_framework::HealthCheckResponse{{
              .conditions = {{{{
                  .status = fuchsia_driver_framework::HealthStatus::kDegraded,
                  .reason_code = "NEIGHBOR_TIMEOUT",
              }}}},
          }}));
  {
    auto hierarchy = inspect::ReadFromVmo(driver_test.driver()->inspector().DuplicateVmo());
    ASSERT_TRUE(hierarchy.is_ok());
    EXPECT_EQ(nullptr, hierarchy.value().GetByPath({"driver_health_check"}));
  }

  // Reporting kSelfFault mirrors the fault details to root/driver_health_check in Inspect.
  driver_test.driver()->ReportHealthAlert(fuchsia_driver_framework::HealthAlert::WithSelfFault(
      fuchsia_driver_framework::HealthCheckResponse{{
          .conditions = {{{{
              .status = fuchsia_driver_framework::HealthStatus::kUnhealthy,
              .reason_code = "SELF_LINK_LOST",
              .message = "PCIe link down",
          }}}},
      }}));
  {
    auto hierarchy = inspect::ReadFromVmo(driver_test.driver()->inspector().DuplicateVmo());
    ASSERT_TRUE(hierarchy.is_ok());
    const auto* hc_node = hierarchy.value().GetByPath({"driver_health_check"});
    ASSERT_NE(nullptr, hc_node);
    EXPECT_EQ("UNHEALTHY",
              hc_node->node().get_property<inspect::StringPropertyValue>("status")->value());
    EXPECT_EQ(nullptr, hc_node->node().get_property<inspect::StringPropertyValue>("level"));
    const auto* condition_node =
        hierarchy.value().GetByPath({"driver_health_check", "conditions", "SELF_LINK_LOST"});
    ASSERT_NE(nullptr, condition_node);
    EXPECT_EQ("UNHEALTHY",
              condition_node->node().get_property<inspect::StringPropertyValue>("status")->value());
    EXPECT_EQ(
        "PCIe link down",
        condition_node->node().get_property<inspect::StringPropertyValue>("message")->value());
  }

  ASSERT_EQ(ZX_OK, driver_test.StopDriver().status_value());
}

#if FUCHSIA_API_LEVEL_AT_LEAST(HEAD)
class SuspendResumeTestDriver2 : public fdf::DriverBase2 {
 public:
  SuspendResumeTestDriver2() : fdf::DriverBase2("suspend_resume_driver2") {}

  static DriverRegistration GetDriverRegistration() {
    return FUCHSIA_DRIVER_REGISTRATION_V1(
        fdf_internal::DriverServer2<SuspendResumeTestDriver2>::initialize,
        fdf_internal::DriverServer2<SuspendResumeTestDriver2>::destroy);
  }

  zx::result<> Start(fdf::DriverContext context) override {
    zx_status_t status = zx::interrupt::create(zx::resource(), 0, ZX_INTERRUPT_VIRTUAL, &wake_irq_);
    if (status != ZX_OK) {
      return zx::error(status);
    }
    irq_handler_.set_object(wake_irq_.get());
    status = irq_handler_.Begin(dispatcher());
    if (status != ZX_OK) {
      return zx::error(status);
    }
    zx::result wake_reg = fdf::WakeVectorRegistration::Create(
        *driver_dispatcher(), zx::unowned_handle(wake_irq_.get()), ZX_SIGNAL_NONE);
    if (wake_reg.is_error()) {
      return wake_reg.take_error();
    }
    wake_registration_ = std::move(*wake_reg);
    return zx::ok();
  }

  void Stop(fdf::StopCompleter completer) override {
    async::PostTask(dispatcher(), [this, completer = std::move(completer)]() mutable {
      stopped_ = true;
      completer(zx::ok());
    });
  }

  void SystemSuspend(fdf::SuspendCompleter completer) override {
    if (suspend_status_ != ZX_OK) {
      completer(zx::error(suspend_status_));
      return;
    }
    // Post a regular task and an always-on task during SystemSuspend.
    // The always-on task must run to complete SystemSuspend, while the regular task must remain
    // paused until after SystemResume completes.
    async::PostTask(driver_dispatcher()->GetAlwaysOnDispatcher()->async_dispatcher(),
                    [this, completer = std::move(completer)]() mutable {
                      suspended_ = true;
                      completer(zx::ok());
                    });
  }

  void SystemResume(std::optional<fuchsia_power_broker::LeaseToken> pe_lease,
                    fdf::ResumeCompleter completer) override {
    if (resume_status_ != ZX_OK) {
      completer(zx::error(resume_status_));
      return;
    }
    lease_ = std::move(pe_lease);
    // Post a regular task to drop the lease. Because the dispatcher is still suspended until
    // completer(zx::ok()) finishes, this task goes into sleep_queue_ and must run after any
    // triggered wake vectors in wake_queue_.
    async::PostTask(dispatcher(), [this]() { lease_.reset(); });
    async::PostTask(driver_dispatcher()->GetAlwaysOnDispatcher()->async_dispatcher(),
                    [this, completer = std::move(completer)]() mutable {
                      suspended_ = false;
                      completer(zx::ok());
                    });
  }

  void TriggerWakeIrq() { ASSERT_EQ(ZX_OK, wake_irq_.trigger(0, zx::time_boot(123))); }

  void PostRegularTask() {
    async::PostTask(dispatcher(), [this]() { regular_tasks_run_++; });
  }

  void set_suspend_status(zx_status_t status) { suspend_status_ = status; }
  void set_resume_status(zx_status_t status) { resume_status_ = status; }

  bool suspended() const { return suspended_; }
  bool stopped() const { return stopped_; }
  bool wake_irq_handled() const { return wake_irq_handled_; }
  size_t regular_tasks_run() const { return regular_tasks_run_; }

 private:
  void HandleIrq(async_dispatcher_t* dispatcher, async::IrqBase* irq, zx_status_t status,
                 const zx_packet_interrupt_t* interrupt) {
    if (status == ZX_OK) {
      EXPECT_FALSE(suspended_);
      EXPECT_TRUE(lease_.has_value());
      EXPECT_EQ(0u, regular_tasks_run_);
      wake_irq_handled_ = true;
      wake_irq_.ack();
    }
  }

  zx::interrupt wake_irq_;
  async::IrqMethod<SuspendResumeTestDriver2, &SuspendResumeTestDriver2::HandleIrq> irq_handler_{
      this};
  fdf::WakeVectorRegistration wake_registration_;
  std::optional<fuchsia_power_broker::LeaseToken> lease_;
  bool suspended_ = false;
  bool stopped_ = false;
  bool wake_irq_handled_ = false;
  size_t regular_tasks_run_ = 0;
  zx_status_t suspend_status_ = ZX_OK;
  zx_status_t resume_status_ = ZX_OK;
};

struct SuspendResumeFixtureConfig final {
  using DriverType = SuspendResumeTestDriver2;
  using EnvironmentType = fdf_testing::MinimalCompatEnvironment;
};

TEST(DriverBase2Test, ForegroundSuspendAndResumePausesDispatchersUntilResumeCompletes) {
  fdf_testing::ForegroundDriverTest<SuspendResumeFixtureConfig> driver_test;
  ASSERT_EQ(ZX_OK, driver_test.StartDriver().status_value());

  ASSERT_EQ(ZX_OK, driver_test.SuspendDriver().status_value());

  // While suspended, only SystemSuspend callbacks on the always-on dispatcher have run.
  EXPECT_TRUE(driver_test.driver()->suspended());
  EXPECT_EQ(0u, driver_test.driver()->regular_tasks_run());

  // Trigger a wakeable interrupt and post a regular task while suspended.
  driver_test.driver()->PostRegularTask();
  driver_test.driver()->TriggerWakeIrq();
  driver_test.WaitForResumeRequest();
  driver_test.runtime().RunUntilIdle();

  // Neither the wakeable interrupt nor the regular task may run before ResumeDriver.
  EXPECT_FALSE(driver_test.driver()->wake_irq_handled());
  EXPECT_EQ(0u, driver_test.driver()->regular_tasks_run());

  zx::eventpair lease, lease_peer;
  ASSERT_EQ(ZX_OK, zx::eventpair::create(0, &lease, &lease_peer));
  ASSERT_EQ(ZX_OK, driver_test.ResumeDriver(std::move(lease)).status_value());
  driver_test.runtime().RunUntilIdle();

  // Wake vectors run immediately after SystemResume completes, before sleep_queue_ tasks.
  EXPECT_FALSE(driver_test.driver()->suspended());
  EXPECT_TRUE(driver_test.driver()->wake_irq_handled());
  EXPECT_EQ(1u, driver_test.driver()->regular_tasks_run());
  zx_signals_t observed = 0;
  EXPECT_EQ(ZX_OK,
            lease_peer.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite_past(), &observed));

  ASSERT_EQ(ZX_OK, driver_test.StopDriver().status_value());
  EXPECT_TRUE(driver_test.driver()->stopped());
}

TEST(DriverBase2Test, BackgroundSuspendAndResumePausesDispatchersUntilResumeCompletes) {
  fdf_testing::BackgroundDriverTest<SuspendResumeFixtureConfig> driver_test;
  ASSERT_EQ(ZX_OK, driver_test.StartDriver().status_value());

  ASSERT_EQ(ZX_OK, driver_test.SuspendDriver().status_value());

  driver_test.RunInDriverContext([](SuspendResumeTestDriver2& driver) {
    EXPECT_TRUE(driver.suspended());
    EXPECT_EQ(0u, driver.regular_tasks_run());
    driver.PostRegularTask();
    driver.TriggerWakeIrq();
  });

  // Wait for the wakeable interrupt to trigger a resume request before calling ResumeDriver().
  driver_test.WaitForResumeRequest();

  // Neither the wakeable interrupt nor the regular task may run before ResumeDriver.
  driver_test.RunInDriverContext([](SuspendResumeTestDriver2& driver) {
    EXPECT_FALSE(driver.wake_irq_handled());
    EXPECT_EQ(0u, driver.regular_tasks_run());
  });

  zx::eventpair lease, lease_peer;
  ASSERT_EQ(ZX_OK, zx::eventpair::create(0, &lease, &lease_peer));
  ASSERT_EQ(ZX_OK, driver_test.ResumeDriver(std::move(lease)).status_value());

  // RunInDriverContext when resumed posts a task to the synchronized dispatcher and waits for it,
  // ensuring all wake_queue_ and sleep_queue_ tasks have completed first.
  driver_test.RunInDriverContext([&](SuspendResumeTestDriver2& driver) {
    EXPECT_FALSE(driver.suspended());
    EXPECT_TRUE(driver.wake_irq_handled());
    EXPECT_EQ(1u, driver.regular_tasks_run());
    zx_signals_t observed = 0;
    EXPECT_EQ(ZX_OK,
              lease_peer.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite_past(), &observed));
  });

  ASSERT_EQ(ZX_OK, driver_test.StopDriver().status_value());
}

TEST(DriverBase2Test, StopDriverWhileSuspendedResumesBeforeStop) {
  fdf_testing::ForegroundDriverTest<SuspendResumeFixtureConfig> driver_test;
  ASSERT_EQ(ZX_OK, driver_test.StartDriver().status_value());

  ASSERT_EQ(ZX_OK, driver_test.SuspendDriver().status_value());
  driver_test.driver()->PostRegularTask();
  EXPECT_TRUE(driver_test.driver()->suspended());
  EXPECT_EQ(0u, driver_test.driver()->regular_tasks_run());

  // Stopping while suspended must resume the driver and its dispatchers before Stop() runs,
  // allowing Stop() to post teardown work to the regular dispatcher.
  ASSERT_EQ(ZX_OK, driver_test.StopDriver().status_value());

  EXPECT_FALSE(driver_test.driver()->suspended());
  EXPECT_EQ(1u, driver_test.driver()->regular_tasks_run());
  EXPECT_TRUE(driver_test.driver()->stopped());
}

TEST(DriverBase2Test, SuspendAndResumeErrorPropagation) {
  {
    fdf_testing::ForegroundDriverTest<SuspendResumeFixtureConfig> driver_test;
    ASSERT_EQ(ZX_OK, driver_test.StartDriver().status_value());
    driver_test.driver()->set_suspend_status(ZX_ERR_IO);
    driver_test.driver()->PostRegularTask();
    EXPECT_EQ(ZX_ERR_IO, driver_test.SuspendDriver().status_value());
    driver_test.runtime().RunUntilIdle();
    EXPECT_FALSE(driver_test.driver()->suspended());
    EXPECT_EQ(0u, driver_test.driver()->regular_tasks_run());

    ASSERT_EQ(ZX_OK, driver_test.StopDriver().status_value());
    EXPECT_EQ(1u, driver_test.driver()->regular_tasks_run());
    EXPECT_TRUE(driver_test.driver()->stopped());
  }

  {
    fdf_testing::ForegroundDriverTest<SuspendResumeFixtureConfig> driver_test;
    ASSERT_EQ(ZX_OK, driver_test.StartDriver().status_value());
    ASSERT_EQ(ZX_OK, driver_test.SuspendDriver().status_value());
    driver_test.driver()->set_resume_status(ZX_ERR_IO);
    EXPECT_EQ(ZX_ERR_IO, driver_test.ResumeDriver().status_value());
    driver_test.runtime().RunUntilIdle();
    EXPECT_TRUE(driver_test.driver()->suspended());
    EXPECT_EQ(0u, driver_test.driver()->regular_tasks_run());

    ASSERT_EQ(ZX_OK, driver_test.StopDriver().status_value());
    EXPECT_EQ(0u, driver_test.driver()->regular_tasks_run());
    EXPECT_TRUE(driver_test.driver()->stopped());
  }
}
#endif

}  // namespace
