// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/bin/driver_manager/driver_runner.h"

#include <fidl/fuchsia.component.decl/cpp/test_base.h>
#include <fidl/fuchsia.component/cpp/test_base.h>
#include <fidl/fuchsia.driver.framework/cpp/test_base.h>
#include <fidl/fuchsia.driver.host/cpp/test_base.h>
#include <fidl/fuchsia.io/cpp/test_base.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async/cpp/task.h>
#include <lib/driver/component/cpp/composite_node_spec.h>
#include <lib/driver/component/cpp/node_add_args.h>
#include <lib/fit/defer.h>
#include <lib/inspect/cpp/reader.h>
#include <lib/inspect/testing/cpp/inspect.h>
#include <lib/sync/cpp/completion.h>

#include <memory>

#include "gmock/gmock.h"
#include "gtest/gtest.h"
#include "src/devices/bin/driver_manager/composite/composite_node_spec.h"
#include "src/devices/bin/driver_manager/driver_development/driver_development_service.h"
#include "src/devices/bin/driver_manager/node.h"
#include "src/devices/bin/driver_manager/testing/fake_driver_index.h"
#include "src/devices/bin/driver_manager/tests/driver_runner_test_fixture.h"

namespace driver_runner {

namespace frunner = fuchsia_component_runner;

using driver_manager::Collection;
using driver_manager::Node;
using testing::ElementsAre;

// This is a parameterized variant of |DriverRunnerTestBase|. This enables each test case being run
// twice, once with the dynamic linker and once not (the legacy path).
class DriverRunnerTest : public DriverRunnerTestBase, public ::testing::WithParamInterface<bool> {
 public:
  void SetUp() override { use_dynamic_linker_ = GetParam(); }

  void SetupDriverRunner(FakeDriverIndex fake_driver_index) {
    if (use_dynamic_linker_) {
      auto driver_host_runner =
          std::make_unique<driver_manager::DriverHostRunner>(dispatcher(), ConnectToRealm());
      DriverRunnerTestBase::SetupDriverRunnerWithDynamicLinker(
          dispatcher(), std::move(driver_host_runner), std::move(fake_driver_index));
    } else {
      DriverRunnerTestBase::SetupDriverRunner(std::move(fake_driver_index));
    }
  }

  void SetupDriverRunner() { SetupDriverRunner(CreateDriverIndex()); }

  void SetupDriverRunnerWithPower(
      fidl::ClientEnd<fuchsia_power_broker::Topology> topology,
      std::optional<fidl::ClientEnd<fuchsia_power_system::CpuElementManager>> cpu_element_mgr =
          std::nullopt,
      bool wait_for_suspending_token = true) {
    auto fake_driver_index = CreateDriverIndex();
    driver_index_.emplace(std::move(fake_driver_index));
    if (use_dynamic_linker_) {
      auto driver_host_runner =
          std::make_unique<driver_manager::DriverHostRunner>(dispatcher(), ConnectToRealm());
      auto load_driver_handler =
          [](zx::unowned_channel bootstrap_sender,
             driver_loader::Loader::DynamicLinkingPassiveAbi dl_passive_abi) mutable {};
      dynamic_linker_ = driver_loader::Loader::Create(dispatcher(), std::move(load_driver_handler));
      driver_runner_.emplace(
          ConnectToRealm(), ConnectToIntrospector(), ConnectToCapabilities(),
          driver_index_->Connect(), inspector_, &LoaderFactory, dispatcher(), false,
          driver_manager::OfferInjector{{
              .power_inject_offer = false,
              .power_suspend_enabled = true,
          }},
          std::move(topology),
          driver_manager::DriverRunner::DynamicLinkerArgs{
              [loader = dynamic_linker_.get()]() { return DynamicLinkerFactory(loader); },
              std::move(driver_host_runner)},
          std::move(cpu_element_mgr), /*wait_for_storage_token=*/false, std::nullopt,
          wait_for_suspending_token);
    } else {
      driver_runner_.emplace(
          ConnectToRealm(), ConnectToIntrospector(), ConnectToCapabilities(),
          driver_index_->Connect(), inspector_, &LoaderFactory, dispatcher(), false,
          driver_manager::OfferInjector{{
              .power_inject_offer = false,
              .power_suspend_enabled = true,
          }},
          std::move(topology), std::nullopt, std::move(cpu_element_mgr),
          /*wait_for_storage_token=*/false, std::nullopt, wait_for_suspending_token);
    }
    SetupDevfs();
    driver_runner().power_manager()->FetchCpuToken();
  }

  zx::result<StartDriverResult> StartRootDriver(bool suspend_enabled = false) {
    if (use_dynamic_linker_) {
      return DriverRunnerTestBase::StartRootDriverDynamicLinking(
          kDefaultDriverHostPkgConfig, kDefaultRootDriverPkgConfig, suspend_enabled);
    } else {
      return DriverRunnerTestBase::StartRootDriver(suspend_enabled);
    }
  }

  StartDriverResult StartSecondDriver(
      std::string_view moniker, bool colocate = false, bool host_restart_on_crash = false,
      bool use_next_vdso = false,
      fidl::ClientEnd<fuchsia_io::Directory> ns_svc = fidl::ClientEnd<fuchsia_io::Directory>(),
      bool suspend_enabled = false) {
    return DriverRunnerTestBase::StartSecondDriver(moniker, colocate, host_restart_on_crash,
                                                   use_next_vdso, use_dynamic_linker(),
                                                   std::move(ns_svc), suspend_enabled);
  }

  // If |use_dynamic_linker| is not provided, it will be generated from the test configuration.
  void ValidateProgram(
      std::optional<::fuchsia_data::Dictionary>& program, std::string_view binary,
      std::string_view colocate, std::string_view host_restart_on_crash,
      std::string_view use_next_vdso,
      std::optional<std::string_view> use_dynamic_linker = std::nullopt,
      const std::optional<std::vector<std::string>>& devfs_class_names = std::nullopt) {
    std::string use_dynamic_linker_str = use_dynamic_linker_ ? "true" : "false";
    if (use_dynamic_linker.has_value()) {
      use_dynamic_linker_str = use_dynamic_linker.value();
    }
    return DriverRunnerTestBase::ValidateProgram(program, binary, colocate, host_restart_on_crash,
                                                 use_next_vdso, use_dynamic_linker_str, "",
                                                 devfs_class_names);
  }

  bool use_dynamic_linker() const { return use_dynamic_linker_; }

 private:
  bool use_dynamic_linker_ = false;
};

// Test RestartWithDictionaryAndPowerDependencies supplying power dependencies and cpu override
// token.
TEST_P(DriverRunnerTest, RestartWithPowerDependenciesAndCpuOverride) {
  auto cleanup = fit::defer([this]() { realm().ClearCreateChildHandlers(); });
  SetupDriverRunner();

  // Enable the introspector, required for binding.
  EnableIntrospector();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  PrepareRealmForSecondDriverComponentStart();
  std::shared_ptr<CreatedChild> child = root_driver->driver->AddChild("second", false, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  bool did_bind_1 = false;
  child->node_controller.value()->WaitForDriver().Then(
      [&did_bind_1](fidl::Result<fuchsia_driver_framework::NodeController::WaitForDriver>& result) {
        if (result.is_ok() && result.value().driver_started_node_token().has_value()) {
          did_bind_1 = true;
          return;
        }

        ZX_ASSERT_MSG(false, " WaitForDriver failed: %s.",
                      result.error_value().FormatDescription().c_str());
      });
  auto [driver, controller] = StartSecondDriver("dev.second", false, false, false, {}, true);
  EXPECT_TRUE(did_bind_1);
  StopListener& stop_listener = ServeStopListener(std::move(controller));

  // Create a dictionary and power dependencies.
  zx::eventpair d_ep1, d_ep2;
  ASSERT_EQ(ZX_OK, zx::eventpair::create(0, &d_ep1, &d_ep2));

  zx::event token;
  ASSERT_EQ(zx::event::create(0, &token), ZX_OK);
  zx_info_handle_basic_t override_token_info{};
  ASSERT_EQ(token.get_info(ZX_INFO_HANDLE_BASIC, &override_token_info, sizeof(override_token_info),
                           nullptr, nullptr),
            ZX_OK);
  std::vector<fuchsia_power_broker::LevelDependency> power_deps;
  power_deps.push_back(fuchsia_power_broker::LevelDependency{{
      .dependent_level = 1,
      .requires_token = std::move(token),
      .requires_level_by_preference = std::vector<uint8_t>{2},
      .remove_with_required_element = true,
  }});

  zx::eventpair release_fence1, release_fence2;
  ASSERT_EQ(ZX_OK, zx::eventpair::create(0, &release_fence1, &release_fence2));

  // The second driver should be restarted.
  realm().AddCreateChildHandler([](const fdecl::CollectionRef& collection, const fdecl::Child& decl,
                                   const std::vector<fdecl::Offer>& offers) {
    if (collection.name() == "boot-drivers" && decl.name().value() == "dev.second" &&
        decl.url().value() == second_driver_url) {
      return true;
    }
    return false;
  });

  zx::event cpu_override_token;
  ASSERT_EQ(zx::event::create(0, &cpu_override_token), ZX_OK);
  zx_info_handle_basic_t cpu_override_info{};
  ASSERT_EQ(cpu_override_token.get_info(ZX_INFO_HANDLE_BASIC, &cpu_override_info,
                                        sizeof(cpu_override_info), nullptr, nullptr),
            ZX_OK);

  driver_runner().RestartWithDictionaryAndPowerDependencies(
      "dev.second", std::move(d_ep1), std::move(power_deps), std::move(cpu_override_token), {},
      std::move(release_fence2));

  // Our driver should get closed.
  while (!stop_listener.is_stopped()) {
    RunLoopUntilIdle();
  }

  // The node should bind again now that it is restarted.
  realm().AddCreateChildHandler([](const fdecl::CollectionRef& collection, const fdecl::Child& decl,
                                   const std::vector<fdecl::Offer>& offers) {
    if (collection.name() == "boot-drivers" && decl.name().value() == "dev.second" &&
        decl.url().value() == second_driver_url) {
      return true;
    }
    return false;
  });
  bool did_bind_2 = false;
  child->node_controller.value()->WaitForDriver().Then(
      [&did_bind_2](fidl::Result<fuchsia_driver_framework::NodeController::WaitForDriver>& result) {
        if (result.is_ok() && result.value().driver_started_node_token().has_value()) {
          did_bind_2 = true;
          return;
        }

        ZX_ASSERT_MSG(false, " WaitForDriver failed: %s.",
                      result.error_value().FormatDescription().c_str());
      });

  async::Loop background_loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  background_loop.StartThread("TestTopologyLoop");

  auto svc_endpoints = fidl::Endpoints<fuchsia_io::Directory>::Create();
  auto test_topology = std::make_unique<TestTopology>(background_loop.dispatcher());
  auto svc_dir = std::make_unique<TestDirectory>(background_loop.dispatcher());
  bool did_connect = false;
  svc_dir->SetDirents({"fuchsia.power.broker.Topology"});
  svc_dir->SetOpenHandler([&test_topology, &did_connect](const std::string& path,
                                                         fidl::ServerEnd<fuchsia_io::Node> object) {
    if (path == "fuchsia.power.broker.Topology") {
      test_topology->Bind(fidl::ServerEnd<fuchsia_power_broker::Topology>(object.TakeChannel()));
      did_connect = true;
    }
  });

  libsync::Completion bound_completion;
  async::PostTask(background_loop.dispatcher(), [&]() {
    svc_dir->Bind(std::move(svc_endpoints.server));
    bound_completion.Signal();
  });
  bound_completion.Wait();

  auto [driver_2, controller_2] =
      StartSecondDriver("dev.second", false, false, false, std::move(svc_endpoints.client), true);
  {
    auto deadline = zx::deadline_after(zx::sec(5));
    while (!did_bind_2 && zx::clock::get_monotonic() < deadline) {
      RunLoopUntilIdle();
      zx::nanosleep(zx::deadline_after(zx::msec(10)));
    }
  }
  EXPECT_TRUE(did_bind_2);
  EXPECT_TRUE(did_connect);
  ServeStopListener(std::move(controller_2));

  // Release the fence, causing the driver to restart again without dependencies.
  release_fence1.reset();
  release_fence2.reset();
  RunLoopUntilIdle();

  // The node should bind again after the revert.
  realm().AddCreateChildHandler([](const fdecl::CollectionRef& collection, const fdecl::Child& decl,
                                   const std::vector<fdecl::Offer>& offers) {
    if (collection.name() == "boot-drivers" && decl.name().value() == "dev.second" &&
        decl.url().value() == second_driver_url) {
      return true;
    }
    return false;
  });
  bool did_bind_3 = false;
  child->node_controller.value()->WaitForDriver().Then(
      [&did_bind_3](fidl::Result<fuchsia_driver_framework::NodeController::WaitForDriver>& result) {
        if (result.is_ok() && result.value().driver_started_node_token().has_value()) {
          did_bind_3 = true;
          return;
        }

        ZX_ASSERT_MSG(false, " WaitForDriver failed: %s.",
                      result.error_value().FormatDescription().c_str());
      });
  auto [driver_3, controller_3] = StartSecondDriver("dev.second", false, false, false, {}, true);
  {
    auto deadline = zx::deadline_after(zx::sec(5));
    while (!did_bind_3 && zx::clock::get_monotonic() < deadline) {
      RunLoopUntilIdle();
      zx::nanosleep(zx::deadline_after(zx::msec(10)));
    }
  }
  EXPECT_TRUE(did_bind_3);
  ServeStopListener(std::move(controller_3));

  libsync::Completion destroy_completion;
  async::PostTask(background_loop.dispatcher(), [&] {
    auto cleanup = fit::defer([&] {
      svc_dir.reset();
      test_topology.reset();
      destroy_completion.Signal();
    });
    // Verify the restarted element preserved the override's non-default preference and removal
    // flag while keeping the CPU override at {1}.
    ASSERT_EQ(test_topology->added_elements().size(), 1u);
    const auto& schema = test_topology->added_elements()[0];
    ASSERT_TRUE(schema.dependencies().has_value());
    ASSERT_EQ(schema.dependencies()->size(), 2u);
    bool saw_override = false;
    bool saw_cpu_override = false;
    for (const auto& dep : *schema.dependencies()) {
      ASSERT_TRUE(dep.requires_token().has_value());
      zx_info_handle_basic_t info{};
      ASSERT_EQ(dep.requires_token()->get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr,
                                               nullptr),
                ZX_OK);
      EXPECT_EQ(dep.dependent_level(), 1u);
      if (info.koid == override_token_info.koid) {
        saw_override = true;
        EXPECT_EQ(dep.requires_level_by_preference(), (std::vector<uint8_t>{2}));
        EXPECT_EQ(dep.remove_with_required_element(), true);
      } else if (info.koid == cpu_override_info.koid) {
        saw_cpu_override = true;
        EXPECT_EQ(dep.requires_level_by_preference(), (std::vector<uint8_t>{1}));
        EXPECT_FALSE(dep.remove_with_required_element().has_value());
      } else {
        ADD_FAILURE() << "Unexpected dependency token koid " << info.koid;
      }
    }
    EXPECT_TRUE(saw_override);
    EXPECT_TRUE(saw_cpu_override);
  });
  destroy_completion.Wait();
  background_loop.Quit();
  background_loop.JoinThreads();

  StopDriverComponent(std::move(root_driver->controller));
}

// Test RestartWithDictionaryAndPowerDependencies with cpu_token_override, but empty power
// dependencies since this is allowed.
TEST_P(DriverRunnerTest, RestartWithCpuTokenOverrideOnly) {
  auto cleanup = fit::defer([this]() { realm().ClearCreateChildHandlers(); });
  SetupDriverRunner();

  // Enable the introspector, required for binding.
  EnableIntrospector();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  PrepareRealmForSecondDriverComponentStart();
  std::shared_ptr<CreatedChild> child = root_driver->driver->AddChild("second", false, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  bool did_bind_4 = false;
  child->node_controller.value()->WaitForDriver().Then(
      [&did_bind_4](fidl::Result<fuchsia_driver_framework::NodeController::WaitForDriver>& result) {
        if (result.is_ok() && result.value().driver_started_node_token().has_value()) {
          did_bind_4 = true;
          return;
        }

        ZX_ASSERT_MSG(false, " WaitForDriver failed: %s.",
                      result.error_value().FormatDescription().c_str());
      });
  auto [driver, controller] = StartSecondDriver("dev.second", false, false, false, {}, true);
  EXPECT_TRUE(did_bind_4);
  StopListener& stop_listener = ServeStopListener(std::move(controller));

  // Create a dictionary and power dependencies.
  zx::eventpair d_ep1, d_ep2;
  ASSERT_EQ(ZX_OK, zx::eventpair::create(0, &d_ep1, &d_ep2));

  zx::event cpu_override_token;
  ASSERT_EQ(zx::event::create(0, &cpu_override_token), ZX_OK);

  zx::eventpair release_fence1, release_fence2;
  ASSERT_EQ(ZX_OK, zx::eventpair::create(0, &release_fence1, &release_fence2));

  // The second driver should be restarted.
  realm().AddCreateChildHandler([](const fdecl::CollectionRef& collection, const fdecl::Child& decl,
                                   const std::vector<fdecl::Offer>& offers) {
    if (collection.name() == "boot-drivers" && decl.name().value() == "dev.second" &&
        decl.url().value() == second_driver_url) {
      return true;
    }
    return false;
  });

  driver_runner().RestartWithDictionaryAndPowerDependencies("dev.second", std::move(d_ep1), {},
                                                            std::move(cpu_override_token), {},
                                                            std::move(release_fence2));

  // Our driver should get closed.
  while (!stop_listener.is_stopped()) {
    RunLoopUntilIdle();
  }

  // The node should bind again now that it is restarted.
  realm().AddCreateChildHandler([](const fdecl::CollectionRef& collection, const fdecl::Child& decl,
                                   const std::vector<fdecl::Offer>& offers) {
    if (collection.name() == "boot-drivers" && decl.name().value() == "dev.second" &&
        decl.url().value() == second_driver_url) {
      return true;
    }
    return false;
  });
  bool did_bind_5 = false;
  child->node_controller.value()->WaitForDriver().Then(
      [&did_bind_5](fidl::Result<fuchsia_driver_framework::NodeController::WaitForDriver>& result) {
        if (result.is_ok() && result.value().driver_started_node_token().has_value()) {
          did_bind_5 = true;
          return;
        }

        ZX_ASSERT_MSG(false, " WaitForDriver failed: %s.",
                      result.error_value().FormatDescription().c_str());
      });

  async::Loop background_loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  background_loop.StartThread("TestTopologyLoop");

  auto svc_endpoints = fidl::Endpoints<fuchsia_io::Directory>::Create();
  auto test_topology = std::make_unique<TestTopology>(background_loop.dispatcher());
  auto svc_dir = std::make_unique<TestDirectory>(background_loop.dispatcher());
  bool did_connect = false;
  svc_dir->SetDirents({"fuchsia.power.broker.Topology"});
  svc_dir->SetOpenHandler([&test_topology, &did_connect](const std::string& path,
                                                         fidl::ServerEnd<fuchsia_io::Node> object) {
    if (path == "fuchsia.power.broker.Topology") {
      test_topology->Bind(fidl::ServerEnd<fuchsia_power_broker::Topology>(object.TakeChannel()));
      did_connect = true;
    }
  });

  libsync::Completion bound_completion;
  async::PostTask(background_loop.dispatcher(), [&]() {
    svc_dir->Bind(std::move(svc_endpoints.server));
    bound_completion.Signal();
  });
  bound_completion.Wait();

  auto [driver_2, controller_2] =
      StartSecondDriver("dev.second", false, false, false, std::move(svc_endpoints.client), true);
  {
    auto deadline = zx::deadline_after(zx::sec(5));
    while (!did_bind_5 && zx::clock::get_monotonic() < deadline) {
      RunLoopUntilIdle();
      zx::nanosleep(zx::deadline_after(zx::msec(10)));
    }
  }
  EXPECT_TRUE(did_bind_5);
  EXPECT_TRUE(did_connect);
  ServeStopListener(std::move(controller_2));

  // Release the fence, causing the driver to restart again and restore the CPU token.
  release_fence1.reset();
  release_fence2.reset();
  RunLoopUntilIdle();

  // The node should bind again after the revert.
  realm().AddCreateChildHandler([](const fdecl::CollectionRef& collection, const fdecl::Child& decl,
                                   const std::vector<fdecl::Offer>& offers) {
    if (collection.name() == "boot-drivers" && decl.name().value() == "dev.second" &&
        decl.url().value() == second_driver_url) {
      return true;
    }
    return false;
  });
  bool did_bind_6 = false;
  child->node_controller.value()->WaitForDriver().Then(
      [&did_bind_6](fidl::Result<fuchsia_driver_framework::NodeController::WaitForDriver>& result) {
        if (result.is_ok() && result.value().driver_started_node_token().has_value()) {
          did_bind_6 = true;
          return;
        }

        ZX_ASSERT_MSG(false, " WaitForDriver failed: %s.",
                      result.error_value().FormatDescription().c_str());
      });
  auto [driver_3, controller_3] = StartSecondDriver("dev.second", false, false, false, {}, true);
  {
    auto deadline = zx::deadline_after(zx::sec(5));
    while (!did_bind_6 && zx::clock::get_monotonic() < deadline) {
      RunLoopUntilIdle();
      zx::nanosleep(zx::deadline_after(zx::msec(10)));
    }
  }
  EXPECT_TRUE(did_bind_6);
  ServeStopListener(std::move(controller_3));

  libsync::Completion destroy_completion;
  async::PostTask(background_loop.dispatcher(), [&]() {
    svc_dir.reset();
    test_topology.reset();
    destroy_completion.Signal();
  });
  destroy_completion.Wait();
  background_loop.Quit();
  background_loop.JoinThreads();

  StopDriverComponent(std::move(root_driver->controller));
}

// Verifies that RestartWithDictionaryAndPowerDependencies accepts node_power_token_overrides
// for child nodes, and that upon driver restart, the target child node's power element token
// matches the provided override token KOID. Also verifies that reverting the release fence resets
// the power token overrides.
TEST_P(DriverRunnerTest, RestartWithNodePowerTokenOverrides) {
  auto cleanup = fit::defer([this]() { realm().ClearCreateChildHandlers(); });
  SetupDriverRunner();

  EnableIntrospector();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  PrepareRealmForSecondDriverComponentStart();
  std::shared_ptr<CreatedChild> child = root_driver->driver->AddChild("second", false, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  bool did_bind_1 = false;
  child->node_controller.value()->WaitForDriver().Then(
      [&did_bind_1](fidl::Result<fuchsia_driver_framework::NodeController::WaitForDriver>& result) {
        if (result.is_ok() && result.value().driver_started_node_token().has_value()) {
          did_bind_1 = true;
          return;
        }
        ZX_ASSERT_MSG(!result.is_ok(), " WaitForDriver succeeded, but no node token provided.");
        ZX_ASSERT_MSG(false, " WaitForDriver failed: %s.",
                      result.error_value().FormatDescription().c_str());
      });
  auto [driver, controller] = StartSecondDriver("dev.second", false, false, false, {}, true);
  EXPECT_TRUE(did_bind_1);
  StopListener& stop_listener = ServeStopListener(std::move(controller));

  zx::eventpair d_ep1, d_ep2;
  ASSERT_EQ(ZX_OK, zx::eventpair::create(0, &d_ep1, &d_ep2));

  zx::event override_token;
  ASSERT_EQ(zx::event::create(0, &override_token), ZX_OK);
  zx::event override_token_copy;
  ASSERT_EQ(override_token.duplicate(ZX_RIGHT_SAME_RIGHTS, &override_token_copy), ZX_OK);

  zx_info_handle_basic_t info;
  ASSERT_EQ(override_token.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr),
            ZX_OK);
  zx_koid_t expected_koid = info.koid;

  std::vector<fuchsia_driver_development::NodePowerTokenOverride> overrides;
  overrides.push_back(fuchsia_driver_development::NodePowerTokenOverride{{
      .target_node = "second",
      .token = std::move(override_token),
  }});

  zx::eventpair release_fence1, release_fence2;
  ASSERT_EQ(ZX_OK, zx::eventpair::create(0, &release_fence1, &release_fence2));

  realm().AddCreateChildHandler([](const fdecl::CollectionRef& collection, const fdecl::Child& decl,
                                   const std::vector<fdecl::Offer>& offers) {
    if (collection.name() == "boot-drivers" && decl.name().value() == "dev.second" &&
        decl.url().value() == second_driver_url) {
      return true;
    }
    return false;
  });

  driver_runner().RestartWithDictionaryAndPowerDependencies("dev.second", std::move(d_ep1), {},
                                                            std::nullopt, std::move(overrides),
                                                            std::move(release_fence2));

  while (!stop_listener.is_stopped()) {
    RunLoopUntilIdle();
  }

  bool did_bind_2 = false;
  child->node_controller.value()->WaitForDriver().Then(
      [&did_bind_2](fidl::Result<fuchsia_driver_framework::NodeController::WaitForDriver>& result) {
        if (result.is_ok() && result.value().driver_started_node_token().has_value()) {
          did_bind_2 = true;
          return;
        }

        ZX_ASSERT_MSG(!result.is_ok(), " WaitForDriver succeeded, but no node token provided.");
        ZX_ASSERT_MSG(false, " WaitForDriver failed: %s.",
                      result.error_value().FormatDescription().c_str());
      });
  auto [driver_2, controller_2] = StartSecondDriver("dev.second", false, false, false, {}, true);
  EXPECT_TRUE(did_bind_2);

  std::shared_ptr<driver_manager::Node> node_ptr = nullptr;
  for (const auto& c : driver_runner().root_node()->children()) {
    if (c->name() == "second") {
      node_ptr = c;
      break;
    }
  }
  ASSERT_NE(node_ptr, nullptr);
  zx::event power_token = node_ptr->DuplicatePowerToken();
  ASSERT_TRUE(power_token.is_valid());
  ASSERT_EQ(power_token.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr),
            ZX_OK);
  EXPECT_EQ(info.koid, expected_koid);

  ServeStopListener(std::move(controller_2));
  release_fence1.reset();
  RunLoopUntilIdle();

  StopDriverComponent(std::move(root_driver->controller));
}

// Start the root driver.
TEST_P(DriverRunnerTest, StartRootDriver) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  StopDriverComponent(std::move(root_driver->controller));
  realm().AssertDestroyedChildren({CreateChildRef("root", "boot-drivers")});
}

// Start the root driver. Make sure that the driver is stopped before the Component is exited.
TEST_P(DriverRunnerTest, StartRootDriver_DriverStopBeforeComponentExit) {
  SetupDriverRunner();

  std::vector<size_t> event_order;

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());
  ServeStopListener(std::move(root_driver->controller), TeardownWatcher(1, event_order));

  root_driver->driver->SetStopHandler([&event_order]() { event_order.push_back(0); });
  root_driver->driver->DropNode();
  EXPECT_TRUE(RunLoopUntilIdle());
  // Make sure the driver was stopped before we told the component framework the driver was stopped.
  EXPECT_THAT(event_order, ElementsAre(0, 1));
}

// Start the root driver, and add a child node owned by the root driver.
TEST_P(DriverRunnerTest, StartRootDriver_AddOwnedChild) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  root_driver->driver->AddChild("second", true, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  StopDriverComponent(std::move(root_driver->controller));
  realm().AssertDestroyedChildren({CreateChildRef("root", "boot-drivers")});
}

// Start the root driver, add a child node, then remove it.
TEST_P(DriverRunnerTest, StartRootDriver_RemoveOwnedChild) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  std::shared_ptr<CreatedChild> created_child =
      root_driver->driver->AddChild("second", true, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  AssertNodeBound(created_child);
  AssertNodeControllerBound(created_child);

  EXPECT_TRUE(created_child->node_controller.value()->Remove().is_ok());
  EXPECT_TRUE(RunLoopUntilIdle());

  AssertNodeNotBound(created_child);
  ASSERT_NE(nullptr, root_driver->driver.get());
  EXPECT_TRUE(root_driver->driver->node().is_valid());

  StopDriverComponent(std::move(root_driver->controller));
  realm().AssertDestroyedChildren({CreateChildRef("root", "boot-drivers")});
}

// Start the root driver, and add two child nodes with duplicate names.
TEST_P(DriverRunnerTest, StartRootDriver_AddOwnedChild_DuplicateNames) {
  SetupDriverRunner();
  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  std::shared_ptr<CreatedChild> child = root_driver->driver->AddChild("second", true, false);
  std::shared_ptr<CreatedChild> invalid_child = root_driver->driver->AddChild("second", true, true);
  EXPECT_TRUE(RunLoopUntilIdle());

  AssertNodeNotBound(invalid_child);
  AssertNodeBound(child);

  ASSERT_NE(nullptr, root_driver->driver.get());
  EXPECT_TRUE(root_driver->driver->node().is_valid());

  StopDriverComponent(std::move(root_driver->controller));
  realm().AssertDestroyedChildren({CreateChildRef("root", "boot-drivers")});
}

// Start the root driver, and add child nodes with names that are not valid devfs entry names or
// that collide with the entries devfs reserves in each device directory.
TEST_P(DriverRunnerTest, StartRootDriver_AddOwnedChild_InvalidNames) {
  SetupDriverRunner();
  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  for (std::string_view name :
       {"", ".", "..", "a/b", "/", "device_controller", "device_topology", "device_protocol"}) {
    SCOPED_TRACE(name);
    std::shared_ptr<CreatedChild> invalid_child = root_driver->driver->AddChild(name, true, true);
    EXPECT_TRUE(RunLoopUntilIdle());
    AssertNodeNotBound(invalid_child);
  }
  {
    const std::string name("a\0b", 3);
    std::shared_ptr<CreatedChild> invalid_child = root_driver->driver->AddChild(name, true, true);
    EXPECT_TRUE(RunLoopUntilIdle());
    AssertNodeNotBound(invalid_child);
  }

  // Names that are valid but contain characters that are folded when forming the component moniker
  // are still accepted.
  std::shared_ptr<CreatedChild> child = root_driver->driver->AddChild("a.b:c", true, false);
  EXPECT_TRUE(RunLoopUntilIdle());
  AssertNodeBound(child);

  ASSERT_NE(nullptr, root_driver->driver.get());
  EXPECT_TRUE(root_driver->driver->node().is_valid());

  StopDriverComponent(std::move(root_driver->controller));
  realm().AssertDestroyedChildren({CreateChildRef("root", "boot-drivers")});
}

// Start the root driver, and add a child node with an offer that is missing a
// source.
TEST_P(DriverRunnerTest, StartRootDriver_AddUnownedChild_OfferMissingSource) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  fdfw::NodeAddArgs args({
      .name = "second",
      .offers2 = {
          {
              fuchsia_driver_framework::Offer::WithZirconTransport(
                  fuchsia_component_decl::Offer::WithService(fdecl::OfferService({
                      .target_name = std::make_optional<std::string>("fuchsia.package.Renamed"),
                  }))),
          },
      },
  });
  std::shared_ptr<CreatedChild> child = root_driver->driver->AddChild(std::move(args), false, true);
  EXPECT_TRUE(RunLoopUntilIdle());
  AssertNodeControllerNotBound(child);

  StopDriverComponent(std::move(root_driver->controller));
  realm().AssertDestroyedChildren({CreateChildRef("root", "boot-drivers")});
}

// Start the root driver, and add a child node with one offer that has a source
// and another that has a target.
TEST_P(DriverRunnerTest, StartRootDriver_AddUnownedChild_OfferHasRef) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  fdfw::NodeAddArgs args({
      .name = "second",
      .offers2 = {
          {
              fuchsia_driver_framework::Offer::WithZirconTransport(
                  fuchsia_component_decl::Offer::WithService(fdecl::OfferService({
                      .source = fdecl::Ref::WithSelf(fdecl::SelfRef()),
                      .source_name = "fuchsia.package.Protocol",
                  }))),
              fuchsia_driver_framework::Offer::WithZirconTransport(
                  fuchsia_component_decl::Offer::WithService(fdecl::OfferService({
                      .source_name = "fuchsia.package.Protocol",
                      .target = fdecl::Ref::WithSelf(fdecl::SelfRef()),
                  }))),
          },
      },
  });
  std::shared_ptr<CreatedChild> child = root_driver->driver->AddChild(std::move(args), false, true);
  EXPECT_TRUE(RunLoopUntilIdle());
  AssertNodeControllerNotBound(child);

  StopDriverComponent(std::move(root_driver->controller));
  realm().AssertDestroyedChildren({CreateChildRef("root", "boot-drivers")});
}

// Start the root driver, and add a child node with duplicate symbols. The child
// node is unowned, so if we did not have duplicate symbols, the second driver
// would bind to it.
TEST_P(DriverRunnerTest, StartRootDriver_AddUnownedChild_DuplicateSymbols) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  fdfw::NodeAddArgs args({
      .name = "second",
      .symbols = {
          {
              fdfw::NodeSymbol({
                  .name = "sym",
                  .address = 0xf00d,
              }),
              fdfw::NodeSymbol({
                  .name = "sym",
                  .address = 0xf00d,
              }),
          },
      },
  });
  std::shared_ptr<CreatedChild> child = root_driver->driver->AddChild(std::move(args), false, true);
  EXPECT_TRUE(RunLoopUntilIdle());
  AssertNodeControllerNotBound(child);

  StopDriverComponent(std::move(root_driver->controller));
  realm().AssertDestroyedChildren({CreateChildRef("root", "boot-drivers")});
}

// Start the root driver, and add a child node that has a symbol without an
// address.
TEST_P(DriverRunnerTest, StartRootDriver_AddUnownedChild_SymbolMissingAddress) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  fdfw::NodeAddArgs args({
      .name = "second",
      .symbols = {
          {
              fdfw::NodeSymbol({
                  .name = std::make_optional<std::string>("sym"),
              }),
          },
      },
  });
  std::shared_ptr<CreatedChild> child = root_driver->driver->AddChild(std::move(args), false, true);
  EXPECT_TRUE(RunLoopUntilIdle());
  AssertNodeControllerNotBound(child);

  StopDriverComponent(std::move(root_driver->controller));
  realm().AssertDestroyedChildren({CreateChildRef("root", "boot-drivers")});
}

// Start the root driver, and add a child node that has a symbol without a name.
TEST_P(DriverRunnerTest, StartRootDriver_AddUnownedChild_SymbolMissingName) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  fdfw::NodeAddArgs args({
      .name = "second",
      .symbols = {
          {
              fdfw::NodeSymbol({
                  .name = std::nullopt,
                  .address = 0xfeed,
              }),
          },
      },
  });
  std::shared_ptr<CreatedChild> child = root_driver->driver->AddChild(std::move(args), false, true);
  EXPECT_TRUE(RunLoopUntilIdle());
  AssertNodeControllerNotBound(child);

  StopDriverComponent(std::move(root_driver->controller));
  realm().AssertDestroyedChildren({CreateChildRef("root", "boot-drivers")});
}

// Start the root driver, and then start a second driver in a new driver host.
TEST_P(DriverRunnerTest, StartSecondDriver_NewDriverHost) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  realm().SetCreateChildHandler(
      [](fdecl::CollectionRef collection, fdecl::Child decl, std::vector<fdecl::Offer> offers) {
        EXPECT_EQ("boot-drivers", collection.name());
        EXPECT_EQ("dev.second", decl.name());
        EXPECT_EQ(second_driver_url, decl.url());

        EXPECT_EQ(1u, offers.size());
        ASSERT_TRUE(offers[0].Which() == fdecl::Offer::Tag::kService);
        auto& service = offers[0].service().value();

        ASSERT_TRUE(service.source().has_value());
        ASSERT_TRUE(service.source().value().Which() == fdecl::Ref::Tag::kChild);
        auto& source_ref = service.source().value().child().value();
        EXPECT_EQ("root", source_ref.name());
        EXPECT_EQ("boot-drivers", source_ref.collection().value_or("missing"));

        ASSERT_TRUE(service.source_name().has_value());
        EXPECT_EQ("fuchsia.package.Protocol", service.source_name().value());
      });

  fdfw::NodeAddArgs args({
      .name = "second",
      .symbols = {
          {
              fdfw::NodeSymbol({
                  .name = "sym",
                  .address = 0xfeed,
              }),
          },
      },
      .offers2 = {
          {
              fuchsia_driver_framework::Offer::WithZirconTransport(
                  fuchsia_component_decl::Offer::WithService(fdecl::OfferService({
                      .source_name = "fuchsia.package.Protocol",
                      .source_instance_filter = std::vector<std::string>{"default"},
                      .renamed_instances = std::vector<fdecl::NameMapping>{
                          fdecl::NameMapping("default", "instance-1"),
                      },
                  }))),
          },
      },
  });

  std::shared_ptr<CreatedChild> child =
      root_driver->driver->AddChild(std::move(args), false, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  bool did_bind = false;
  child->node_controller.value()->WaitForDriver().Then(
      [&did_bind](fidl::Result<fuchsia_driver_framework::NodeController::WaitForDriver>& result) {
        if (result.is_ok() && result.value().driver_started_node_token().has_value()) {
          did_bind = true;
          return;
        }

        ZX_ASSERT_MSG(false, " WaitForDriver failed: %s.",
                      result.error_value().FormatDescription().c_str());
      });

  auto [driver, controller] = StartSecondDriver("root.second");
  EXPECT_TRUE(did_bind);
  ServeStopListener(std::move(controller));

  driver->CloseBinding();
  driver->DropNode();
  StopDriverComponent(std::move(root_driver->controller));
  realm().AssertDestroyedChildren(
      {CreateChildRef("root", "boot-drivers"), CreateChildRef("dev.second", "boot-drivers")});
}

// Start the root driver, and then start a second driver in the same driver
// host.
TEST_P(DriverRunnerTest, StartSecondDriver_SameDriverHost) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  PrepareRealmForSecondDriverComponentStart();
  fdfw::NodeAddArgs args({
      .name = "second",
      .symbols = {
          {
              fdfw::NodeSymbol({
                  .name = "sym",
                  .address = 0xfeed,
              }),
          },
      },
      .offers2 = {
          {
              fuchsia_driver_framework::Offer::WithZirconTransport(
                  fuchsia_component_decl::Offer::WithService(fdecl::OfferService({
                      .source_name = "fuchsia.package.Protocol",
                      .source_instance_filter = std::vector<std::string>{"default"},
                      .renamed_instances = std::vector<fdecl::NameMapping>{
                          fdecl::NameMapping("default", "instance-1"),
                      },
                  }))),
          },
      },
  });

  std::shared_ptr<CreatedChild> child =
      root_driver->driver->AddChild(std::move(args), false, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  bool did_bind = false;
  child->node_controller.value()->WaitForDriver().Then(
      [&did_bind](fidl::Result<fuchsia_driver_framework::NodeController::WaitForDriver>& result) {
        if (result.is_ok() && result.value().driver_started_node_token().has_value()) {
          did_bind = true;
          return;
        }

        ZX_ASSERT_MSG(false, " WaitForDriver failed: %s.",
                      result.error_value().FormatDescription().c_str());
      });

  auto second_driver_config = kDefaultSecondDriverPkgConfig;
  std::string binary = std::string(second_driver_config.main_module.open_path);
  StartDriverHandler start_handler = [this, binary](TestDriver* driver,
                                                    fdfw::DriverStartArgs start_args) {
    auto& symbols = start_args.symbols().value();
    EXPECT_EQ(1u, symbols.size());
    EXPECT_EQ("sym", symbols[0].name().value());
    EXPECT_EQ(0xfeedu, symbols[0].address());
    ValidateProgram(start_args.program(), binary, "true", "false", "false");
  };
  auto [driver, controller] = StartDriverWithConfig("dev.second",
                                                    {
                                                        .url = second_driver_url,
                                                        .binary = binary,
                                                        .colocate = true,
                                                        .use_dynamic_linker = use_dynamic_linker(),
                                                    },
                                                    std::move(start_handler), second_driver_config);
  ServeStopListener(std::move(controller));

  driver->CloseBinding();
  driver->DropNode();
  StopDriverComponent(std::move(root_driver->controller));
  EXPECT_TRUE(did_bind);
  realm().AssertDestroyedChildren(
      {CreateChildRef("root", "boot-drivers"), CreateChildRef("dev.second", "boot-drivers")});
}

// Start the root driver, and then start a second driver that we match based on
// node properties.
TEST_P(DriverRunnerTest, StartSecondDriver_UseProperties) {
  FakeDriverIndex driver_index(
      dispatcher(), [](auto args) -> zx::result<FakeDriverIndex::MatchResult> {
        if (args.has_properties() && args.properties()[0].key.get() == "second_node_prop" &&
            args.properties()[0].value.is_int_value() &&
            args.properties()[0].value.int_value() == 0x2301) {
          return zx::ok(FakeDriverIndex::MatchResult{
              .url = second_driver_url,
          });
        } else {
          return zx::error(ZX_ERR_NOT_FOUND);
        }
      });
  SetupDriverRunner(std::move(driver_index));

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  PrepareRealmForSecondDriverComponentStart();
  fdfw::NodeAddArgs args({
      .name = "second",
      .properties2 = {
          {
              fdf::MakeProperty2("second_node_prop", 0x2301u),
          },
      },
  });

  std::shared_ptr<CreatedChild> child =
      root_driver->driver->AddChild(std::move(args), false, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  auto [driver, controller] = StartSecondDriver("dev.second", true);
  ServeStopListener(std::move(controller));

  driver->CloseBinding();
  driver->DropNode();
  StopDriverComponent(std::move(root_driver->controller));
  realm().AssertDestroyedChildren(
      {CreateChildRef("root", "boot-drivers"), CreateChildRef("dev.second", "boot-drivers")});
}

TEST_P(DriverRunnerTest, CheckOnBindNode) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  PrepareRealmForSecondDriverComponentStart();
  fdfw::NodeAddArgs args({
      .name = "second",
      .properties2 = {
          {
              fdf::MakeProperty2("second_node_prop", 0x2301u),
          },
      },
  });

  std::shared_ptr<CreatedChild> child =
      root_driver->driver->AddChild(std::move(args), false, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  std::optional<zx::event> node_token;
  child->node_controller.value()->WaitForDriver().Then(
      [&node_token](fidl::Result<fuchsia_driver_framework::NodeController::WaitForDriver>& result) {
        if (result.is_ok() && result.value().driver_started_node_token().has_value()) {
          node_token = std::move(result.value().driver_started_node_token().value());
          return;
        }

        ZX_ASSERT_MSG(false, " WaitForDriver failed: %s.",
                      result.error_value().FormatDescription().c_str());
      });

  auto [driver, controller] = StartSecondDriver("dev.second", true);
  ServeStopListener(std::move(controller));

  ASSERT_TRUE(node_token.has_value());
  zx_info_handle_basic_t info;
  ASSERT_EQ(node_token->get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr),
            ZX_OK);

  ASSERT_TRUE(driver->node_token().has_value());
  zx_info_handle_basic_t info2;
  ASSERT_EQ(
      driver->node_token()->get_info(ZX_INFO_HANDLE_BASIC, &info2, sizeof(info2), nullptr, nullptr),
      ZX_OK);

  ASSERT_EQ(info.koid, info2.koid);

  driver->CloseBinding();
  driver->DropNode();
  StopDriverComponent(std::move(root_driver->controller));
  realm().AssertDestroyedChildren(
      {CreateChildRef("root", "boot-drivers"), CreateChildRef("dev.second", "boot-drivers")});
}

// Disable the second driver and try to create a Node that would bind to it. The node should fail
// to match a driver.
TEST_P(DriverRunnerTest, SecondNodeWithDisabledSecondDriver) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  // Disable the second-driver url, and restart with rematching of the requested.
  driver_index().disable_driver_url(second_driver_url);

  fidl::Arena arena;
  auto devfs = fuchsia_driver_framework::wire::DevfsAddArgs::Builder(arena)
                   .connector_supports(fuchsia_device_fs::ConnectionType::kController)
                   .class_name("driver_runner_test")
                   .Build();
  auto args = fuchsia_driver_framework::wire::NodeAddArgs::Builder(arena)
                  .name(arena, "second")
                  .devfs_args(devfs)
                  .Build();
  auto child = root_driver->driver->AddChild(fidl::ToNatural(args), false, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  EXPECT_EQ(1u, driver_runner().bind_manager().NumOrphanedResources());

  bool bind_failed = false;
  child->node_controller.value()->WaitForDriver().Then(
      [&bind_failed](
          fidl::Result<fuchsia_driver_framework::NodeController::WaitForDriver>& result) {
        if (result.is_ok() && result.value().match_error().has_value() &&
            result.value().match_error().value() == ZX_ERR_NOT_FOUND) {
          bind_failed = true;
          return;
        }

        ZX_ASSERT_MSG(false, " WaitForDriver did not get expected error");
      });

  // Mark the boot-up as complete so the error gets emitted out.
  driver_runner().BootupDoneForTesting();
  RunLoopUntilIdle();
  EXPECT_TRUE(bind_failed);

  StopDriverComponent(std::move(root_driver->controller));
  // Only the root node was destroyed since the second node never created a component.
  realm().AssertDestroyedChildren({CreateChildRef("root", "boot-drivers")});
}

// Start the second driver, and then disable and rematch it which should make it available for
// matching. Undisable the driver and then restart with rematch, which should get the node again.
TEST_P(DriverRunnerTest, StartSecondDriver_DisableAndRematch_UndisableAndRestart) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  PrepareRealmForSecondDriverComponentStart();
  std::shared_ptr<CreatedChild> child = root_driver->driver->AddChild("second", false, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  auto [driver, controller] = StartSecondDriver("dev.second");
  StopListener& stop_listener = ServeStopListener(std::move(controller));

  EXPECT_EQ(0u, driver_runner().bind_manager().NumOrphanedResources());

  // Disable the second-driver url, and restart with rematching of the requested.
  driver_index().disable_driver_url(second_driver_url);
  zx::result count = driver_runner().RestartNodesColocatedWithDriverUrl(
      second_driver_url, fuchsia_driver_development::RestartRematchFlags::kRequested);
  EXPECT_EQ(1u, count.value());

  // Our driver should get closed.
  while (!stop_listener.is_stopped()) {
    RunLoopUntilIdle();
  }

  // Since we disabled the driver url, the rematch should have not gotten a match, and therefore
  // the node should haver become orphaned.
  EXPECT_EQ(1u, driver_runner().bind_manager().NumOrphanedResources());

  // Undisable the driver, and try binding all available nodes. This should cause it to get
  // started again.
  driver_index().un_disable_driver_url(second_driver_url);

  PrepareRealmForSecondDriverComponentStart();
  driver_runner().TryBindAllAvailable();
  EXPECT_TRUE(RunLoopUntilIdle());

  auto [driver_2, controller_2] = StartSecondDriver("dev.second");
  ServeStopListener(std::move(controller_2));

  // This list should be empty now that it got bound again.
  EXPECT_EQ(0u, driver_runner().bind_manager().NumOrphanedResources());

  StopDriverComponent(std::move(root_driver->controller));
  // The node was destroyed twice.
  realm().AssertDestroyedChildren({CreateChildRef("root", "boot-drivers"),
                                   CreateChildRef("dev.second", "boot-drivers"),
                                   CreateChildRef("dev.second", "boot-drivers")});
}

TEST_P(DriverRunnerTest, RestartNodesCrossColocatedWithDriverUrl) {
  SetupDriverRunner();

  driver_index().set_match_callback([](auto args) -> zx::result<FakeDriverIndex::MatchResult> {
    if (args.name().get() == "second") {
      return zx::ok(FakeDriverIndex::MatchResult{
          .url = second_driver_url,
      });
    }
    if (args.name().get() == "third") {
      return zx::ok(FakeDriverIndex::MatchResult{
          .url = "fuchsia-boot:///#meta/third-driver.cm",
      });
    }
    return zx::error(ZX_ERR_NOT_FOUND);
  });

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  fdfw::NodeAddArgs args1;
  args1.name() = "second";
  args1.driver_host() = "shared-host";
  PrepareRealmForSecondDriverComponentStart();
  std::shared_ptr<CreatedChild> second =
      root_driver->driver->AddChild(std::move(args1), false, false);
  EXPECT_TRUE(RunLoopUntilIdle());
  auto [driver1, controller1] = StartSecondDriver("dev.second");
  StopListener& stop_listener1 = ServeStopListener(std::move(controller1));

  fdfw::NodeAddArgs args2;
  args2.name() = "third";
  args2.driver_host() = "shared-host";
  PrepareRealmForDriverComponentStart("dev.third", "fuchsia-boot:///#meta/third-driver.cm");
  std::shared_ptr<CreatedChild> third =
      root_driver->driver->AddChild(std::move(args2), false, false);
  EXPECT_TRUE(RunLoopUntilIdle());
  auto third_driver_config = kDefaultThirdDriverPkgConfig;
  std::string binary = std::string(third_driver_config.main_module.open_path);
  StartDriverHandler start_handler2 = [this, binary](TestDriver* driver,
                                                     fdfw::DriverStartArgs start_args) {
    EXPECT_FALSE(start_args.symbols().has_value());
    ValidateProgram(start_args.program(), binary, "false", "false", "false",
                    use_dynamic_linker() ? "true" : "false");
  };
  auto [driver2, controller2] =
      StartDriverWithConfig("dev.third",
                            {
                                .url = "fuchsia-boot:///#meta/third-driver.cm",
                                .binary = binary,
                                .colocate = false,
                                .use_dynamic_linker = use_dynamic_linker(),
                            },
                            std::move(start_handler2), third_driver_config);
  driver2->SetDontCloseBindingInStop();
  StopListener& stop_listener2 = ServeStopListener(std::move(controller2));

  EXPECT_EQ(0u, driver_runner().bind_manager().NumOrphanedResources());

  PrepareRealmForSecondDriverComponentStart();

  // Prepare for third driver at the same time as the restart will happen on both.
  realm().AddCreateChildHandler([](const fdecl::CollectionRef& collection, const fdecl::Child& decl,
                                   const std::vector<fdecl::Offer>& offers) {
    if (collection.name() == "boot-drivers" && decl.name() == "dev.third") {
      EXPECT_EQ("fuchsia-boot:///#meta/third-driver.cm", decl.url());
      return true;
    }
    return false;
  });

  zx::result count = driver_runner().RestartNodesColocatedWithDriverUrl(
      second_driver_url, fuchsia_driver_development::RestartRematchFlags::kRequested);
  EXPECT_EQ(1u, count.value());
  EXPECT_TRUE(RunLoopUntilIdle());

  // dev.second has finished stopping, but dev.third's driver is still in Stop(), so the shared
  // driver host component must not be destroyed yet, while its colocation name is already cleared
  // so restarting nodes do not reuse the dying host.
  EXPECT_TRUE(stop_listener1.is_stopped());
  EXPECT_FALSE(stop_listener2.is_stopped());
  EXPECT_EQ(
      nullptr,
      static_cast<driver_manager::NodeManager&>(driver_runner()).GetDriverHost("shared-host"));
  realm().AssertDestroyedChildren({
      CreateChildRef("dev.second", "boot-drivers"),
  });

  // Queue creation of the new "shared-host" while dev.third is still in Stop(), then finish
  // stopping dev.third so that DestroyDriverHostComponent runs after the new host is queued and
  // preserves the new host's colocation name.
  PrepareRealmForStartDriverHost(false);
  zx::result new_host = static_cast<driver_manager::NodeManager&>(driver_runner())
                            .CreateDriverHost(false, "shared-host");
  ASSERT_EQ(ZX_OK, new_host.status_value());
  EXPECT_EQ(
      new_host.value(),
      static_cast<driver_manager::NodeManager&>(driver_runner()).GetDriverHost("shared-host"));

  driver2->CloseBinding();
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(stop_listener2.is_stopped());
  EXPECT_EQ(
      new_host.value(),
      static_cast<driver_manager::NodeManager&>(driver_runner()).GetDriverHost("shared-host"));

  StopDriverComponent(std::move(root_driver->controller));

  // The nodes were destroyed twice, along with the old and recreated shared host.
  realm().AssertDestroyedChildren({
      CreateChildRef("root", "boot-drivers"),
      CreateChildRef("dev.second", "boot-drivers"),
      CreateChildRef("dev.second", "boot-drivers"),
      CreateChildRef("dev.third", "boot-drivers"),
      CreateChildRef("dev.third", "boot-drivers"),
      CreateChildRef("driver-host-shared-host", "driver-hosts"),
  });
}

// Start the second driver with host_restart_on_crash enabled, and then kill the driver host, and
// observe the node start the driver again in another host. Done by both a node client drop, and a
// driver host server binding close.
TEST_P(DriverRunnerTest, StartSecondDriverHostRestartOnCrash) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  PrepareRealmForSecondDriverComponentStart();
  std::shared_ptr<CreatedChild> child = root_driver->driver->AddChild("second", false, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  auto [driver_1, controller_1] = StartSecondDriver("dev.second", false, true);
  StopListener& stop_listener_1 = ServeStopListener(std::move(controller_1));

  EXPECT_EQ(0u, driver_runner().bind_manager().NumOrphanedResources());

  // Stop the driver host binding.
  PrepareRealmForSecondDriverComponentStart();
  driver_1->CloseBinding();
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(stop_listener_1.is_stopped());

  // The driver host and driver should be started again by the node.
  auto [driver_2, controller_2] = StartSecondDriver("dev.second", false, true);
  StopListener& stop_listener_2 = ServeStopListener(std::move(controller_2));

  // Drop the node client binding.
  PrepareRealmForSecondDriverComponentStart();
  driver_2->DropNode();
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(stop_listener_2.is_stopped());

  // The driver host and driver should be started again by the node.
  auto [driver_3, controller_3] = StartSecondDriver("dev.second", false, true);
  StopListener& stop_listener_3 = ServeStopListener(std::move(controller_3));

  // Now try to drop the node and close the binding at the same time. They should not break each
  // other.
  PrepareRealmForSecondDriverComponentStart();
  driver_3->CloseBinding();
  EXPECT_TRUE(RunLoopUntilIdle());
  driver_3->DropNode();
  EXPECT_FALSE(RunLoopUntilIdle());
  EXPECT_TRUE(stop_listener_3.is_stopped());

  // The driver host and driver should be started again by the node.
  auto [driver_4, controller_4] = StartSecondDriver("dev.second", false, true);
  StopListener& stop_listener_4 = ServeStopListener(std::move(controller_4));

  // Again try to drop the node and close the binding at the same time but in opposite order.
  PrepareRealmForSecondDriverComponentStart();
  driver_4->DropNode();
  EXPECT_TRUE(RunLoopUntilIdle());
  driver_4->CloseBinding();
  EXPECT_FALSE(RunLoopUntilIdle());
  EXPECT_TRUE(stop_listener_4.is_stopped());

  // The driver host and driver should be started again by the node.
  auto [driver_5, controller_5] = StartSecondDriver("dev.second", false, true);
  StopListener& stop_listener_5 = ServeStopListener(std::move(controller_5));

  // Finally don't RunLoopUntilIdle in between the two.
  PrepareRealmForSecondDriverComponentStart();
  driver_5->CloseBinding();
  driver_5->DropNode();
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(stop_listener_5.is_stopped());

  // The driver host and driver should be started again by the node.
  auto [driver_6, controller_6] = StartSecondDriver("dev.second", false, true);
  ServeStopListener(std::move(controller_6));

  StopDriverComponent(std::move(root_driver->controller));

  realm().AssertDestroyedChildren(
      {CreateChildRef("root", "boot-drivers"), CreateChildRef("dev.second", "boot-drivers"),
       CreateChildRef("dev.second", "boot-drivers"), CreateChildRef("dev.second", "boot-drivers"),
       CreateChildRef("dev.second", "boot-drivers"), CreateChildRef("dev.second", "boot-drivers"),
       CreateChildRef("dev.second", "boot-drivers")});
}

// Start the second driver with use_next_vdso enabled,
TEST_P(DriverRunnerTest, StartSecondDriver_UseNextVdso) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  PrepareRealmForSecondDriverComponentStart();
  std::shared_ptr<CreatedChild> child = root_driver->driver->AddChild("second", false, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  auto [driver_1, controller_1] = StartSecondDriver("dev.second", true, false, true);
  ServeStopListener(std::move(controller_1));

  EXPECT_EQ(0u, driver_runner().bind_manager().NumOrphanedResources());

  StopDriverComponent(std::move(root_driver->controller));
  realm().AssertDestroyedChildren(
      {CreateChildRef("root", "boot-drivers"), CreateChildRef("dev.second", "boot-drivers")});
}

// The root driver adds a node that only binds after a RequestBind() call.
TEST_P(DriverRunnerTest, BindThroughRequest) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  std::shared_ptr<CreatedChild> child = root_driver->driver->AddChild("child", false, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  ASSERT_EQ(1u, driver_runner().bind_manager().NumOrphanedResources());

  driver_index().set_match_callback([](auto args) -> zx::result<FakeDriverIndex::MatchResult> {
    return zx::ok(FakeDriverIndex::MatchResult{
        .url = second_driver_url,
    });
  });

  PrepareRealmForDriverComponentStart("dev.child", second_driver_url);
  AssertNodeControllerBound(child);
  child->node_controller.value()
      ->RequestBind(fdfw::NodeControllerRequestBindRequest())
      .Then([](fidl::Result<fdfw::NodeController::RequestBind>& result) {
        if (result.is_error()) {
          fdf_log::error("RequestBind error: {}", result.error_value().FormatDescription());
        }
        EXPECT_TRUE(result.is_ok());
      });
  EXPECT_TRUE(RunLoopUntilIdle());
  ASSERT_EQ(0u, driver_runner().bind_manager().NumOrphanedResources());

  auto [driver, controller] = StartSecondDriver("dev.child");
  ServeStopListener(std::move(controller));

  driver->CloseBinding();
  driver->DropNode();
  StopDriverComponent(std::move(root_driver->controller));
  realm().AssertDestroyedChildren(
      {CreateChildRef("root", "boot-drivers"), CreateChildRef("dev.child", "boot-drivers")});
}

// The root driver adds a node that only binds after a RequestBind() call. Then Restarts through
// RequestBind() with force_rebind, once without a url suffix, and another with the url suffix.
TEST_P(DriverRunnerTest, BindAndRestartThroughRequest) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  std::shared_ptr<CreatedChild> child = root_driver->driver->AddChild("child", false, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  ASSERT_EQ(1u, driver_runner().bind_manager().NumOrphanedResources());

  driver_index().set_match_callback([](auto args) -> zx::result<FakeDriverIndex::MatchResult> {
    if (args.has_driver_url_suffix()) {
      return zx::ok(FakeDriverIndex::MatchResult{
          .url = "fuchsia-boot:///#meta/third-driver.cm",
      });
    }
    return zx::ok(FakeDriverIndex::MatchResult{
        .url = second_driver_url,
    });
  });

  // Prepare realm for the second-driver CreateChild.
  PrepareRealmForDriverComponentStart("dev.child", second_driver_url);

  // Bind the child node to the second-driver driver.
  auto bind_request = fdfw::NodeControllerRequestBindRequest();
  child->node_controller.value()
      ->RequestBind(fdfw::NodeControllerRequestBindRequest())
      .Then([](fidl::Result<fdfw::NodeController::RequestBind>& result) {
        if (result.is_error()) {
          fdf_log::error("RequestBind error: {}", result.error_value().FormatDescription());
        }
        EXPECT_TRUE(result.is_ok());
      });
  EXPECT_TRUE(RunLoopUntilIdle());
  ASSERT_EQ(0u, driver_runner().bind_manager().NumOrphanedResources());

  // Get the second-driver running.
  auto [driver_1, controller_1] = StartSecondDriver("dev.child");
  ServeStopListener(std::move(controller_1));

  // Prepare realm for the second-driver CreateChild again.
  PrepareRealmForDriverComponentStart("dev.child", second_driver_url);

  // Request rebind of the second-driver to the node.
  child->node_controller.value()
      ->RequestBind(fdfw::NodeControllerRequestBindRequest({
          .force_rebind = true,
      }))
      .Then([](fidl::Result<fdfw::NodeController::RequestBind>& result) {
        if (result.is_error()) {
          fdf_log::error("RequestBind error: {}", result.error_value().FormatDescription());
        }
        EXPECT_TRUE(result.is_ok());
      });
  EXPECT_TRUE(RunLoopUntilIdle());

  // Get the second-driver running again.
  auto [driver_2, controller_2] = StartSecondDriver("dev.child");
  ServeStopListener(std::move(controller_2));

  // Prepare realm for the third-driver CreateChild.
  PrepareRealmForDriverComponentStart("dev.child", "fuchsia-boot:///#meta/third-driver.cm");

  // Request rebind of the node with the third-driver.
  child->node_controller.value()
      ->RequestBind(fdfw::NodeControllerRequestBindRequest({
          .force_rebind = true,
          .driver_url_suffix = "third",
      }))
      .Then([](fidl::Result<fdfw::NodeController::RequestBind>& result) {
        if (result.is_error()) {
          fdf_log::error("RequestBind error: {}", result.error_value().FormatDescription());
        }
        EXPECT_TRUE(result.is_ok());
      });
  EXPECT_TRUE(RunLoopUntilIdle());

  // Get the third-driver running.
  auto third_driver_config = kDefaultThirdDriverPkgConfig;
  std::string binary = std::string(third_driver_config.main_module.open_path);
  StartDriverHandler start_handler = [&](TestDriver* driver, fdfw::DriverStartArgs start_args) {
    EXPECT_FALSE(start_args.symbols().has_value());
    ValidateProgram(start_args.program(), binary, "false", "false", "false");
  };
  auto third_driver = StartDriverWithConfig("dev.child",
                                            {
                                                .url = "fuchsia-boot:///#meta/third-driver.cm",
                                                .binary = binary,
                                                .use_dynamic_linker = use_dynamic_linker(),
                                            },
                                            std::move(start_handler), third_driver_config);
  ServeStopListener(std::move(third_driver.controller));

  StopDriverComponent(std::move(root_driver->controller));
  realm().AssertDestroyedChildren({
      CreateChildRef("root", "boot-drivers"),
      CreateChildRef("dev.child", "boot-drivers"),
      CreateChildRef("dev.child", "boot-drivers"),
      CreateChildRef("dev.child", "boot-drivers"),
  });
}

// Start the root driver, and then add a child node that does not bind to a
// second driver.
TEST_P(DriverRunnerTest, StartSecondDriver_UnknownNode) {
  SetupDriverRunner();

  // Unknown driver request in this test requires enabling the introspector's GetMoniker.
  EnableIntrospector();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  std::shared_ptr<CreatedChild> child = root_driver->driver->AddChild("unknown-node", false, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  StartDriver("root", {.close = true, .use_dynamic_linker = use_dynamic_linker()});
  ASSERT_EQ(1u, driver_runner().bind_manager().NumOrphanedResources());

  StopDriverComponent(std::move(root_driver->controller));
  realm().AssertDestroyedChildren({CreateChildRef("root", "boot-drivers")});
}

// Start the root driver, and then add a child node that only binds to a base driver.
TEST_P(DriverRunnerTest, StartSecondDriver_BindOrphanToBaseDriver) {
  bool base_drivers_loaded = false;
  FakeDriverIndex fake_driver_index(
      dispatcher(), [&base_drivers_loaded](auto args) -> zx::result<FakeDriverIndex::MatchResult> {
        if (base_drivers_loaded) {
          if (args.name().get() == "second") {
            return zx::ok(FakeDriverIndex::MatchResult{
                .url = second_driver_url,
            });
          }
        }
        return zx::error(ZX_ERR_NOT_FOUND);
      });
  SetupDriverRunner(std::move(fake_driver_index));

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  fdfw::NodeAddArgs args({
      .name = "second",
      .properties2 = {
          {
              fdfw::NodeProperty2({
                  .key = "driver.prop-one",
                  .value = fdfw::NodePropertyValue::WithStringValue("value"),
              }),
          },
      },
  });
  std::shared_ptr<CreatedChild> child =
      root_driver->driver->AddChild(std::move(args), false, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  // Make sure the node we added was orphaned.
  ASSERT_EQ(1u, driver_runner().bind_manager().NumOrphanedResources());

  // Set the handlers for the new driver.
  PrepareRealmForSecondDriverComponentStart();

  // Tell driver index to return the second driver, and wait for base drivers to load.
  base_drivers_loaded = true;
  driver_runner().TryBindAllAvailable();
  ASSERT_TRUE(RunLoopUntilIdle());

  driver_index().InvokeWatchDriverResponse();
  ASSERT_TRUE(RunLoopUntilIdle());

  // See that we don't have an orphan anymore.
  ASSERT_EQ(0u, driver_runner().bind_manager().NumOrphanedResources());

  StopDriverComponent(std::move(root_driver->controller));
  realm().AssertDestroyedChildren(
      {CreateChildRef("root", "boot-drivers"), CreateChildRef("dev.second", "boot-drivers")});
}

// Start the second driver, and then unbind its associated node.
TEST_P(DriverRunnerTest, StartSecondDriver_UnbindSecondNode) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  PrepareRealmForSecondDriverComponentStart();
  std::shared_ptr<CreatedChild> child = root_driver->driver->AddChild("second", false, false);
  EXPECT_TRUE(RunLoopUntilIdle());
  auto [driver, controller] = StartSecondDriver("dev.second");
  StopListener& stop_listener = ServeStopListener(std::move(controller));

  // Unbinding the second node stops the driver bound to it.
  driver->DropNode();
  while (!stop_listener.is_stopped()) {
    RunLoopUntilIdle();
  }

  StopDriverComponent(std::move(root_driver->controller));
  realm().AssertDestroyedChildren(
      {CreateChildRef("root", "boot-drivers"), CreateChildRef("dev.second", "boot-drivers")});
}

// Start the second driver, and then close the associated Driver protocol
// channel.
TEST_P(DriverRunnerTest, StartSecondDriver_CloseSecondDriver) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  PrepareRealmForSecondDriverComponentStart();
  std::shared_ptr<CreatedChild> child = root_driver->driver->AddChild("second", false, false);
  EXPECT_TRUE(RunLoopUntilIdle());
  auto [driver, controller] = StartSecondDriver("dev.second");
  StopListener& stop_listener = ServeStopListener(std::move(controller));

  // Closing the Driver protocol channel of the second driver causes the driver
  // to be stopped.
  driver->CloseBinding();
  while (!stop_listener.is_stopped()) {
    RunLoopUntilIdle();
  }

  StopDriverComponent(std::move(root_driver->controller));
  realm().AssertDestroyedChildren(
      {CreateChildRef("root", "boot-drivers"), CreateChildRef("dev.second", "boot-drivers")});
}

// Start a chain of drivers, and then unbind the second driver's node.
TEST_P(DriverRunnerTest, StartDriverChain_UnbindSecondNode) {
  FakeDriverIndex driver_index(dispatcher(),
                               [](auto args) -> zx::result<FakeDriverIndex::MatchResult> {
                                 std::string name(args.name().get());
                                 return zx::ok(FakeDriverIndex::MatchResult{
                                     .url = "fuchsia-boot:///#meta/" + name + "-driver.cm",
                                 });
                               });
  SetupDriverRunner(std::move(driver_index));

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  constexpr size_t kMaxNodes = 10;

  // The drivers vector will start with the root.
  std::vector<StartDriverResult> drivers;
  drivers.reserve(kMaxNodes + 1);
  drivers.emplace_back(std::move(root_driver.value()));

  std::vector<std::shared_ptr<CreatedChild>> children;
  children.reserve(kMaxNodes);

  std::string component_moniker = "dev";
  for (size_t i = 0; i < kMaxNodes; i++) {
    auto child_name = "node-" + std::to_string(i);
    component_moniker += "." + child_name;
    PrepareRealmForDriverComponentStart(component_moniker,
                                        "fuchsia-boot:///#meta/" + child_name + "-driver.cm");
    children.emplace_back(drivers.back().driver->AddChild(child_name, false, false));
    EXPECT_TRUE(RunLoopUntilIdle());

    auto driver_config = kDefaultDriverPkgConfig;
    std::string binary = std::string(driver_config.main_module.open_path);
    StartDriverHandler start_handler = [this, binary](TestDriver* driver,
                                                      fdfw::DriverStartArgs start_args) {
      EXPECT_FALSE(start_args.symbols().has_value());
      ValidateProgram(start_args.program(), binary, "false", "false", "false");
    };
    drivers.emplace_back(StartDriverWithConfig(
        component_moniker,
        {
            .url = "fuchsia-boot:///#meta/node-" + std::to_string(i) + "-driver.cm",
            .binary = binary,
            .use_dynamic_linker = use_dynamic_linker(),
        },
        std::move(start_handler), driver_config));
  }

  // Unbinding the second node stops all drivers bound in the sub-tree, in a
  // depth-first order.
  std::vector<size_t> indices;
  size_t listeners = 0;

  // Start at 1 since 0 is the root driver.
  for (size_t i = 1; i < drivers.size(); i++) {
    ServeStopListener(std::move(drivers[i].controller), TeardownWatcher(listeners + 1, indices));
    listeners++;
  }

  drivers[1].driver->DropNode();
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_THAT(indices, ElementsAre(10, 9, 8, 7, 6, 5, 4, 3, 2, 1));

  StopDriverComponent(std::move(drivers[0].controller));
  realm().AssertDestroyedChildren(
      {CreateChildRef("root", "boot-drivers"), CreateChildRef("dev.node-0", "boot-drivers"),
       CreateChildRef("dev.node-0.node-1", "boot-drivers"),
       CreateChildRef("dev.node-0.node-1.node-2", "boot-drivers"),
       CreateChildRef("dev.node-0.node-1.node-2.node-3", "boot-drivers"),
       CreateChildRef("dev.node-0.node-1.node-2.node-3.node-4", "boot-drivers"),
       CreateChildRef("dev.node-0.node-1.node-2.node-3.node-4.node-5", "boot-drivers"),
       CreateChildRef("dev.node-0.node-1.node-2.node-3.node-4.node-5.node-6", "boot-drivers"),
       CreateChildRef("dev.node-0.node-1.node-2.node-3.node-4.node-5.node-6.node-7",
                      "boot-drivers"),
       CreateChildRef("dev.node-0.node-1.node-2.node-3.node-4.node-5.node-6.node-7.node-8",
                      "boot-drivers"),
       CreateChildRef("dev.node-0.node-1.node-2.node-3.node-4.node-5.node-6.node-7.node-8.node-9",
                      "boot-drivers")});
}

// Start the second driver, and then unbind the root node.
TEST_P(DriverRunnerTest, StartSecondDriver_UnbindRootNode) {
  SetupDriverRunner();

  std::vector<size_t> indices;

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());
  StopListener& stop_listener_root =
      ServeStopListener(std::move(root_driver->controller), TeardownWatcher(0, indices));

  PrepareRealmForSecondDriverComponentStart();
  std::shared_ptr<CreatedChild> child = root_driver->driver->AddChild("second", false, false);
  EXPECT_TRUE(RunLoopUntilIdle());
  auto [driver, controller] = StartSecondDriver("dev.second");
  StopListener& stop_listener_second =
      ServeStopListener(std::move(controller), TeardownWatcher(1, indices));

  // Unbinding the root node stops all drivers.
  root_driver->driver->DropNode();

  while (!stop_listener_second.is_stopped() || !stop_listener_root.is_stopped()) {
    RunLoopUntilIdle();
  }

  EXPECT_THAT(indices, ElementsAre(1, 0));
}

// Start the second driver, and then Stop the root node.
TEST_P(DriverRunnerTest, StartSecondDriver_StopRootNode) {
  SetupDriverRunner();

  // These represent the order that Driver::Stop is called
  std::vector<size_t> driver_stop_indices;
  // These represent the order that the component stop happens.
  std::vector<size_t> indices;

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());
  StopListener& stop_listener_root =
      ServeStopListener(std::move(root_driver->controller), TeardownWatcher(0, indices));

  root_driver->driver->SetStopHandler(
      [&driver_stop_indices]() { driver_stop_indices.push_back(0); });

  PrepareRealmForSecondDriverComponentStart();
  std::shared_ptr<CreatedChild> child = root_driver->driver->AddChild("second", false, false);
  EXPECT_TRUE(RunLoopUntilIdle());
  auto [driver, controller] = StartSecondDriver("dev.second");
  StopListener& stop_listener_second =
      ServeStopListener(std::move(controller), TeardownWatcher(1, indices));

  driver->SetStopHandler([&driver_stop_indices]() { driver_stop_indices.push_back(1); });

  // Simulate the Component Framework calling Stop on the root driver.
  [[maybe_unused]] auto result = stop_listener_root.client()->Stop();

  while (!stop_listener_second.is_stopped() || !stop_listener_root.is_stopped()) {
    RunLoopUntilIdle();
  }

  // Check that the driver components were shut down in order.
  EXPECT_THAT(indices, ElementsAre(1, 0));
  // Check that Driver::Stop was called in order.
  EXPECT_THAT(driver_stop_indices, ElementsAre(1, 0));
}

// Start the second driver, stop the root driver, and block while waiting on the
// second driver to shut down.
TEST_P(DriverRunnerTest, StartSecondDriver_BlockOnSecondDriver) {
  SetupDriverRunner();

  std::vector<size_t> indices;

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());
  StopListener& stop_listener_root =
      ServeStopListener(std::move(root_driver->controller), TeardownWatcher(0, indices));

  PrepareRealmForSecondDriverComponentStart();
  std::shared_ptr<CreatedChild> child = root_driver->driver->AddChild("second", false, false);
  EXPECT_TRUE(RunLoopUntilIdle());
  auto [driver, controller] = StartSecondDriver("dev.second");
  StopListener& stop_listener_second =
      ServeStopListener(std::move(controller), TeardownWatcher(1, indices));

  // When the second driver gets asked to stop, don't drop the binding,
  // which means DriverRunner will wait for the binding to drop.
  driver->SetDontCloseBindingInStop();

  // Stopping the root driver stops all drivers, but is blocked waiting on the
  // second driver to stop.
  [[maybe_unused]] auto result = stop_listener_root.client()->Stop();
  EXPECT_TRUE(RunLoopUntilIdle());
  // Nothing has shut down yet, since we are waiting.
  EXPECT_THAT(indices, ElementsAre());

  // Attempt to add a child node to a removed node.
  driver->AddChild("should_fail", false, true);
  EXPECT_TRUE(RunLoopUntilIdle());

  // Unbind the second node, indicating the second driver has stopped, thereby
  // continuing the stop sequence.
  driver->CloseBinding();

  while (!stop_listener_second.is_stopped() || !stop_listener_root.is_stopped()) {
    RunLoopUntilIdle();
  }

  EXPECT_THAT(indices, ElementsAre(1, 0));
}

TEST_P(DriverRunnerTest, CreateAndBindCompositeNodeSpec) {
  SetupDriverRunner();

  // Add a match for the composite node spec that we are creating.
  std::string name("test-group");

  const fuchsia_driver_framework::CompositeNodeSpec fidl_spec(
      {.name = name,
       .parents2 = std::vector<fuchsia_driver_framework::ParentSpec2>{
           fuchsia_driver_framework::ParentSpec2({
               .bind_rules = {fdf::MakeAcceptBindRule("dev_group_id", 0u)},
               .properties = {fdf::MakeProperty2("dev_group_id", 0u)},
           }),
           fuchsia_driver_framework::ParentSpec2({
               .bind_rules = {fdf::MakeAcceptBindRule("dev_group_id", 1u)},
               .properties = {fdf::MakeProperty2("dev_group_id", 1u)},
           })}});

  auto spec = std::make_unique<driver_manager::CompositeNodeSpec>(
      driver_manager::CompositeNodeSpecCreateInfo{
          .name = name,
          .parents = fidl_spec.parents2().value(),
      },
      dispatcher(), &driver_runner());
  fidl::Arena<> arena;

  driver_runner().composite_node_spec_manager().AddSpec(
      fidl::ToWire(arena, fidl_spec), std::move(spec),
      [](fit::result<fuchsia_driver_framework::CompositeNodeSpecError> result) {
        ASSERT_TRUE(result.is_ok());
      });
  EXPECT_TRUE(RunLoopUntilIdle());

  ASSERT_EQ(
      2u,
      driver_runner().composite_node_spec_manager().specs().at(name)->GetParentResources().size());

  ASSERT_FALSE(
      driver_runner().composite_node_spec_manager().specs().at(name)->GetParentResources().at(0));

  ASSERT_FALSE(
      driver_runner().composite_node_spec_manager().specs().at(name)->GetParentResources().at(1));

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  std::shared_ptr<CreatedChild> child_0 =
      root_driver->driver->AddChild(fdfw::NodeAddArgs({
                                        .name = "dev-group-0",
                                        .properties2 = {{fdf::MakeProperty2("dev_group_id", 0u)}},
                                    }),
                                    false, false);
  std::shared_ptr<CreatedChild> child_1 =
      root_driver->driver->AddChild(fdfw::NodeAddArgs({
                                        .name = "dev-group-1",
                                        .properties2 = {{fdf::MakeProperty2("dev_group_id", 1u)}},
                                    }),
                                    false, false);

  PrepareRealmForDriverComponentStart("dev.dev-group-1.test-group",
                                      "fuchsia-boot:///#meta/composite-driver.cm");
  EXPECT_TRUE(RunLoopUntilIdle());

  ASSERT_TRUE(
      driver_runner().composite_node_spec_manager().specs().at(name)->GetParentResources().at(0));

  ASSERT_TRUE(
      driver_runner().composite_node_spec_manager().specs().at(name)->GetParentResources().at(1));

  auto composite_driver_config = kDefaultCompositeDriverPkgConfig;
  std::string binary = std::string(composite_driver_config.main_module.open_path);
  StartDriverHandler start_handler = [this, binary](TestDriver* driver,
                                                    fdfw::DriverStartArgs start_args) {
    ValidateProgram(start_args.program(), binary, "true", "false", "false");
  };
  auto composite_driver =
      StartDriverWithConfig("dev.dev-group-1.test-group",
                            {
                                .url = "fuchsia-boot:///#meta/composite-driver.cm",
                                .binary = binary,
                                .colocate = true,
                                .use_dynamic_linker = use_dynamic_linker(),
                            },
                            std::move(start_handler), composite_driver_config);
  ServeStopListener(std::move(composite_driver.controller));

  auto hierarchy = Inspect();
  ASSERT_NO_FATAL_FAILURE(CheckNode(hierarchy, {
                                                   .node_name = {"node_topology"},
                                                   .child_names = {"dev"},
                                               }));

  ASSERT_NO_FATAL_FAILURE(CheckNode(hierarchy, {.node_name = {"node_topology", "dev"},
                                                .child_names = {"dev-group-0", "dev-group-1"},
                                                .str_properties = {
                                                    {"driver", root_driver_url},
                                                }}));

  ASSERT_NO_FATAL_FAILURE(CheckNode(
      hierarchy,
      {.node_name = {"node_topology", "dev", "dev-group-0"}, .child_names = {"test-group"}}));

  ASSERT_NO_FATAL_FAILURE(CheckNode(
      hierarchy,
      {.node_name = {"node_topology", "dev", "dev-group-1"}, .child_names = {"test-group"}}));

  ASSERT_NO_FATAL_FAILURE(
      CheckNode(hierarchy, {.node_name = {"node_topology", "dev", "dev-group-0", "test-group"},
                            .str_properties = {
                                {"driver", "fuchsia-boot:///#meta/composite-driver.cm"},
                            }}));

  StopDriverComponent(std::move(root_driver->controller));
  realm().AssertDestroyedChildren({CreateChildRef("root", "boot-drivers"),
                                   CreateChildRef("dev.dev-group-1.test-group", "boot-drivers")});
}

TEST_P(DriverRunnerTest, CompositeNodeSpecDefersAssemblyWhileParentUnbindingChildren) {
  SetupDriverRunner();

  std::string name("test-group");
  const std::vector<fuchsia_driver_framework::ParentSpec2> parents = {
      fuchsia_driver_framework::ParentSpec2({
          .bind_rules = {fdf::MakeAcceptBindRule("dev_group_id", 0u)},
          .properties = {fdf::MakeProperty2("dev_group_id", 0u)},
      }),
      fuchsia_driver_framework::ParentSpec2({
          .bind_rules = {fdf::MakeAcceptBindRule("dev_group_id", 1u)},
          .properties = {fdf::MakeProperty2("dev_group_id", 1u)},
      }),
  };
  const fuchsia_driver_framework::CompositeNodeSpec fidl_spec({
      .name = name,
      .parents2 = parents,
  });
  auto spec = std::make_unique<driver_manager::CompositeNodeSpec>(
      driver_manager::CompositeNodeSpecCreateInfo{
          .name = name,
          .parents = parents,
      },
      dispatcher(), &driver_runner());
  fidl::Arena<> arena;
  driver_runner().composite_node_spec_manager().AddSpec(
      fidl::ToWire(arena, fidl_spec), std::move(spec),
      [](fit::result<fuchsia_driver_framework::CompositeNodeSpecError> result) {
        ASSERT_TRUE(result.is_ok());
      });
  EXPECT_TRUE(RunLoopUntilIdle());

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  // Park parent 0 in the spec, then hold it in UnbindChildren() via an existing child.
  std::shared_ptr<CreatedChild> child_0 =
      root_driver->driver->AddChild(fdfw::NodeAddArgs({
                                        .name = "dev-group-0",
                                        .properties2 = {{fdf::MakeProperty2("dev_group_id", 0u)}},
                                    }),
                                    false, false);
  EXPECT_TRUE(RunLoopUntilIdle());
  auto* spec_ptr = driver_runner().composite_node_spec_manager().specs().at(name).get();
  ASSERT_TRUE(spec_ptr->GetParentResources().at(0).has_value());

  std::shared_ptr<driver_manager::Node> parent_0 = driver_runner().root_node()->children().front();
  auto existing_child =
      std::make_shared<driver_manager::Node>("existing", parent_0, &driver_runner(), dispatcher());
  existing_child->AddToParents();
  auto [comp_client, comp_server] = fidl::Endpoints<fuchsia_component::Controller>::Create();
  existing_child->SetController(std::move(comp_client));

  auto [dev_client, dev_server] = fidl::Endpoints<fuchsia_device::Controller>::Create();
  fidl::ServerBindingGroup<fuchsia_device::Controller> dev_bindings;
  dev_bindings.AddBinding(dispatcher(), std::move(dev_server), parent_0.get(),
                          fidl::kIgnoreBindingClosure);
  fidl::WireClient<fuchsia_device::Controller> dev_controller(std::move(dev_client), dispatcher());

  bool unbind_completed = false;
  dev_controller->UnbindChildren().ThenExactlyOnce([&unbind_completed](auto& result) {
    ASSERT_TRUE(result.ok());
    ASSERT_TRUE(result->is_ok());
    unbind_completed = true;
  });
  EXPECT_TRUE(RunLoopUntilIdle());
  ASSERT_FALSE(unbind_completed);
  ASSERT_TRUE(parent_0->IsUnbindingChildren());
  ASSERT_FALSE(parent_0->IsShuttingDown());

  // Bind healthy sibling parent 1 while parent 0 is still unbinding children: must not assemble
  // or attach a composite during UnbindChildren().
  std::shared_ptr<CreatedChild> child_1 =
      root_driver->driver->AddChild(fdfw::NodeAddArgs({
                                        .name = "dev-group-1",
                                        .properties2 = {{fdf::MakeProperty2("dev_group_id", 1u)}},
                                    }),
                                    false, false);
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_FALSE(unbind_completed);
  EXPECT_EQ(1u, parent_0->children().size());
  EXPECT_FALSE(spec_ptr->completed_composite_node().has_value());

  // Finishing UnbindChildren() must automatically assemble the deferred composite and start it.
  PrepareRealmForDriverComponentStart("dev.dev-group-1.test-group",
                                      "fuchsia-boot:///#meta/composite-driver.cm");
  comp_server.reset();
  EXPECT_TRUE(RunLoopUntilIdle());

  EXPECT_TRUE(unbind_completed);
  ASSERT_TRUE(spec_ptr->completed_composite_node().has_value());
  ASSERT_FALSE(spec_ptr->completed_composite_node()->expired());

  auto composite_driver_config = kDefaultCompositeDriverPkgConfig;
  auto composite_driver = StartDriverWithConfig(
      "dev.dev-group-1.test-group",
      {
          .url = "fuchsia-boot:///#meta/composite-driver.cm",
          .binary = std::string(composite_driver_config.main_module.open_path),
          .colocate = true,
          .use_dynamic_linker = use_dynamic_linker(),
      },
      [](TestDriver*, fdfw::DriverStartArgs) {}, composite_driver_config);
  ServeStopListener(std::move(composite_driver.controller));

  // Unbinding children after assembly must destroy the composite without rebuilding it.
  bool second_unbind_completed = false;
  dev_controller->UnbindChildren().ThenExactlyOnce([&second_unbind_completed](auto& result) {
    ASSERT_TRUE(result.ok());
    ASSERT_TRUE(result->is_ok());
    second_unbind_completed = true;
  });
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(second_unbind_completed);
  EXPECT_TRUE(parent_0->children().empty());
  EXPECT_TRUE(spec_ptr->completed_composite_node()->expired());

  StopDriverComponent(std::move(root_driver->controller));
  realm().AssertDestroyedChildren({
      CreateChildRef("root", "boot-drivers"),
      CreateChildRef("dev.dev-group-1.test-group", "boot-drivers"),
  });
}

// Start a driver and inspect the driver runner.
TEST_P(DriverRunnerTest, StartAndInspect) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  PrepareRealmForSecondDriverComponentStart();
  fdfw::NodeAddArgs args({
      .name = "second",
      .symbols = {
          {
              fdfw::NodeSymbol({
                  .name = "symbol-A",
                  .address = 0x2301,
              }),
              fdfw::NodeSymbol({
                  .name = "symbol-B",
                  .address = 0x1985,
              }),
          },
      },
      .offers2 = {
          {
              fuchsia_driver_framework::Offer::WithZirconTransport(
                  fuchsia_component_decl::Offer::WithService(fdecl::OfferService({
                      .source_name = "fuchsia.package.ProtocolA",
                      .source_instance_filter = std::vector<std::string>{"default"},
                      .renamed_instances = std::vector<fdecl::NameMapping>{
                          fdecl::NameMapping("default", "instance-1"),
                      },
                  }))),
              fuchsia_driver_framework::Offer::WithZirconTransport(
                  fuchsia_component_decl::Offer::WithService(fdecl::OfferService({
                      .source_name = "fuchsia.package.ProtocolB",
                      .source_instance_filter = std::vector<std::string>{"default"},
                      .renamed_instances = std::vector<fdecl::NameMapping>{
                          fdecl::NameMapping("default", "instance-1"),
                      },
                  }))),
          },
      },
  });
  std::shared_ptr<CreatedChild> child =
      root_driver->driver->AddChild(std::move(args), false, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  auto hierarchy = Inspect();
  ASSERT_EQ("root", hierarchy.node().name());
  ASSERT_EQ(3ul, hierarchy.children().size());

  ASSERT_NO_FATAL_FAILURE(CheckNode(hierarchy, {
                                                   .node_name = {"node_topology"},
                                                   .child_names = {"dev"},
                                               }));

  ASSERT_NO_FATAL_FAILURE(CheckNode(hierarchy, {.node_name = {"node_topology", "dev"},
                                                .child_names = {"second"},
                                                .str_properties = {
                                                    {"driver", root_driver_url},
                                                }}));

  ASSERT_NO_FATAL_FAILURE(CheckNode(
      hierarchy, {.node_name = {"node_topology", "dev", "second"},
                  .child_names = {},
                  .str_properties = {{"driver", "unbound"}},
                  .array_str_properties = {
                      {"offers", {"fuchsia.package.ProtocolA", "fuchsia.package.ProtocolB"}},
                      {"symbols", {"symbol-A", "symbol-B"}},
                  }}));

  ASSERT_NO_FATAL_FAILURE(CheckNode(hierarchy, {
                                                   .node_name = {"orphan_nodes"},
                                               }));
  ASSERT_NO_FATAL_FAILURE(CheckNode(hierarchy, {
                                                   .node_name = {"composite_node_specs"},
                                               }));

  StopDriverComponent(std::move(root_driver->controller));
  realm().AssertDestroyedChildren(
      {CreateChildRef("root", "boot-drivers"), CreateChildRef("dev.second", "boot-drivers")});
}

TEST_P(DriverRunnerTest, TestTearDownNodeTreeWithManyChildren) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  std::vector<std::shared_ptr<CreatedChild>> children;
  for (size_t i = 0; i < 100; i++) {
    children.emplace_back(root_driver->driver->AddChild("child" + std::to_string(i), false, false));
    EXPECT_TRUE(RunLoopUntilIdle());
  }

  Unbind();
}

TEST_P(DriverRunnerTest, TestBindResultTracker) {
  bool callback_called = false;
  bool* callback_called_ptr = &callback_called;

  auto callback = [callback_called_ptr](
                      fidl::VectorView<fuchsia_driver_development::wire::NodeBindingInfo> results) {
    ASSERT_EQ(std::string_view("node_name"), results[0].node_name().get());
    ASSERT_EQ(std::string_view("driver_url"), results[0].driver_url().get());
    ASSERT_EQ(1ul, results.size());
    *callback_called_ptr = true;
  };

  driver_manager::BindResultTracker tracker(3, std::move(callback));
  ASSERT_EQ(false, callback_called);
  tracker.ReportNoBind();
  ASSERT_EQ(false, callback_called);
  tracker.ReportSuccessfulBind(std::string_view("node_name"), "driver_url");
  ASSERT_EQ(false, callback_called);
  tracker.ReportNoBind();
  ASSERT_EQ(true, callback_called);

  callback_called = false;
  auto callback_two =
      [callback_called_ptr](
          fidl::VectorView<fuchsia_driver_development::wire::NodeBindingInfo> results) {
        ASSERT_EQ(0ul, results.size());
        *callback_called_ptr = true;
      };

  driver_manager::BindResultTracker tracker_two(3, std::move(callback_two));
  ASSERT_EQ(false, callback_called);
  tracker_two.ReportNoBind();
  ASSERT_EQ(false, callback_called);
  tracker_two.ReportNoBind();
  ASSERT_EQ(false, callback_called);
  tracker_two.ReportNoBind();
  ASSERT_EQ(true, callback_called);

  callback_called = false;
  auto callback_three =
      [callback_called_ptr](
          fidl::VectorView<fuchsia_driver_development::wire::NodeBindingInfo> results) {
        ASSERT_EQ(std::string_view("node_name"), results[0].node_name().get());
        ASSERT_EQ(std::string_view("test_spec"),
                  results[0].composite_parents()[0].composite().spec().name().get());
        ASSERT_EQ(std::string_view("test_spec_2"),
                  results[0].composite_parents()[1].composite().spec().name().get());
        ASSERT_EQ(1ul, results.size());
        *callback_called_ptr = true;
      };

  driver_manager::BindResultTracker tracker_three(3, std::move(callback_three));
  ASSERT_EQ(false, callback_called);
  tracker_three.ReportNoBind();
  ASSERT_EQ(false, callback_called);
  tracker_three.ReportNoBind();
  ASSERT_EQ(false, callback_called);

  {
    tracker_three.ReportSuccessfulBind(std::string_view("node_name"),
                                       std::vector{
                                           fdfw::CompositeParent{{
                                               .composite = fdfw::CompositeInfo{{
                                                   .spec = fdfw::CompositeNodeSpec{{
                                                       .name = "test_spec",
                                                   }},
                                               }},
                                           }},
                                           fdfw::CompositeParent{{
                                               .composite = fdfw::CompositeInfo{{
                                                   .spec = fdfw::CompositeNodeSpec{{
                                                       .name = "test_spec_2",
                                                   }},
                                               }},
                                           }},
                                       });
  }

  ASSERT_EQ(true, callback_called);
}

// Start the root driver, add a child node, and verify that the child node's device controller is
// reachable.
TEST_P(DriverRunnerTest, ConnectToDeviceController) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  const char* kChildName = "node-1";
  std::shared_ptr<CreatedChild> created_child =
      root_driver->driver->AddChild(kChildName, true, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  auto device_controller = ConnectToDeviceController(kChildName);

  // Call one of the device controller's method in order to verify that the controller works.
  device_controller->GetTopologicalPath().Then(
      [](fidl::WireUnownedResult<fuchsia_device::Controller::GetTopologicalPath>& reply) {
        ASSERT_EQ(reply.status(), ZX_OK);
        ASSERT_TRUE(reply->is_ok());
        ASSERT_EQ(reply.value()->path.get(), "/dev/node-1");
      });
  EXPECT_TRUE(RunLoopUntilIdle());
}

// Start the root driver, add a child node, and verify that calling the child's device controller's
// `ConnectToController` FIDL method works.
TEST_P(DriverRunnerTest, ConnectToControllerFidlMethod) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  const char* kChildName = "node-1";
  std::shared_ptr<CreatedChild> created_child =
      root_driver->driver->AddChild(kChildName, true, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  auto device_controller_1 = ConnectToDeviceController(kChildName);

  auto controller_endpoints = fidl::Endpoints<fuchsia_device::Controller>::Create();
  fidl::OneWayStatus result =
      device_controller_1->ConnectToController(std::move(controller_endpoints.server));
  ASSERT_TRUE(RunLoopUntilIdle());
  ASSERT_EQ(result.status(), ZX_OK);

  fidl::WireClient<fuchsia_device::Controller> device_controller_2{
      std::move(controller_endpoints.client), dispatcher()};

  // Verify that the two device controllers connect to the same device server.
  // This is done by verifying the topological paths returned by the device controllers are the
  // same.
  std::string topological_path_1;
  device_controller_1->GetTopologicalPath().Then(
      [&](fidl::WireUnownedResult<fuchsia_device::Controller::GetTopologicalPath>& reply) {
        ASSERT_EQ(reply.status(), ZX_OK);
        ASSERT_TRUE(reply->is_ok());
        topological_path_1 = reply.value()->path.get();
      });

  std::string topological_path_2;
  device_controller_2->GetTopologicalPath().Then(
      [&](fidl::WireUnownedResult<fuchsia_device::Controller::GetTopologicalPath>& reply) {
        ASSERT_EQ(reply.status(), ZX_OK);
        ASSERT_TRUE(reply->is_ok());
        topological_path_2 = reply.value()->path.get();
      });

  ASSERT_TRUE(RunLoopUntilIdle());
  ASSERT_EQ(topological_path_1, topological_path_2);
}

// Verify that device controller's Bind FIDL method works.
TEST_P(DriverRunnerTest, DeviceControllerBind) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  std::shared_ptr<CreatedChild> child = root_driver->driver->AddChild("child", false, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  ASSERT_EQ(1u, driver_runner().bind_manager().NumOrphanedResources());

  driver_index().set_match_callback([](auto args) -> zx::result<FakeDriverIndex::MatchResult> {
    EXPECT_EQ(args.driver_url_suffix().get(), second_driver_url);
    return zx::ok(FakeDriverIndex::MatchResult{
        .url = second_driver_url,
    });
  });

  PrepareRealmForDriverComponentStart("dev.child", second_driver_url);
  AssertNodeControllerBound(child);

  // Bind the driver.
  ASSERT_EQ(1u, driver_runner().bind_manager().NumOrphanedResources());
  auto device_controller = ConnectToDeviceController("child");
  device_controller->Bind(fidl::StringView::FromExternal(second_driver_url))
      .Then([](fidl::WireUnownedResult<fuchsia_device::Controller::Bind>& reply) {
        ASSERT_EQ(reply.status(), ZX_OK);
      });
  ASSERT_TRUE(RunLoopUntilIdle());

  // Verify the driver was bound.
  ASSERT_EQ(0u, driver_runner().bind_manager().NumOrphanedResources());
  auto [driver, controller] = StartSecondDriver("dev.child");
  ServeStopListener(std::move(controller));

  driver->CloseBinding();
  driver->DropNode();
  StopDriverComponent(std::move(root_driver->controller));
  realm().AssertDestroyedChildren(
      {CreateChildRef("root", "boot-drivers"), CreateChildRef("dev.child", "boot-drivers")});
}

TEST_P(DriverRunnerTest, LogStackTrace_Success) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  auto& node_token = root_driver->driver->node_token();
  ASSERT_TRUE(node_token.has_value());

  zx::event token_copy;
  ASSERT_EQ(ZX_OK, node_token->duplicate(ZX_RIGHT_SAME_RIGHTS, &token_copy));

  auto debug_client = fidl::WireClient<fuchsia_driver_token::Debug>(ConnectToDebug(), dispatcher());

  bool callback_called = false;
  debug_client->LogStackTrace(std::move(token_copy))
      .ThenExactlyOnce(
          [&callback_called](
              fidl::WireUnownedResult<fuchsia_driver_token::Debug::LogStackTrace>& result) {
            ASSERT_TRUE(result.ok());
            ASSERT_TRUE(result->is_ok());
            callback_called = true;
          });

  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(callback_called);
  EXPECT_TRUE(driver_host().stack_trace_triggered());
}

TEST_P(DriverRunnerTest, LogStackTrace_NotFound) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  zx::event random_token;
  ASSERT_EQ(ZX_OK, zx::event::create(0, &random_token));

  auto debug_client = fidl::WireClient<fuchsia_driver_token::Debug>(ConnectToDebug(), dispatcher());

  bool callback_called = false;
  debug_client->LogStackTrace(std::move(random_token))
      .ThenExactlyOnce(
          [&callback_called](
              fidl::WireUnownedResult<fuchsia_driver_token::Debug::LogStackTrace>& result) {
            ASSERT_TRUE(result.ok());
            ASSERT_TRUE(result->is_error());
            ASSERT_EQ(ZX_ERR_NOT_FOUND, result->error_value());
            callback_called = true;
          });

  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(callback_called);
  EXPECT_FALSE(driver_host().stack_trace_triggered());
}

TEST_P(DriverRunnerTest, GetHostKoid_Success) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  auto& node_token = root_driver->driver->node_token();
  ASSERT_TRUE(node_token.has_value());

  zx::event token_copy;
  ASSERT_EQ(ZX_OK, node_token->duplicate(ZX_RIGHT_SAME_RIGHTS, &token_copy));

  auto debug_client = fidl::WireClient<fuchsia_driver_token::Debug>(ConnectToDebug(), dispatcher());

  bool callback_called = false;
  debug_client->GetHostKoid(std::move(token_copy))
      .ThenExactlyOnce(
          [&callback_called,
           this](fidl::WireUnownedResult<fuchsia_driver_token::Debug::GetHostKoid>& result) {
            ASSERT_TRUE(result.ok());
            ASSERT_TRUE(result->is_ok());
            EXPECT_EQ(driver_host().process_koid(), result->value()->host_koid);
            callback_called = true;
          });

  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(callback_called);
}

TEST_P(DriverRunnerTest, GetHostKoid_NotFound) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  zx::event random_token;
  ASSERT_EQ(ZX_OK, zx::event::create(0, &random_token));

  auto debug_client = fidl::WireClient<fuchsia_driver_token::Debug>(ConnectToDebug(), dispatcher());

  bool callback_called = false;
  debug_client->GetHostKoid(std::move(random_token))
      .ThenExactlyOnce(
          [&callback_called](
              fidl::WireUnownedResult<fuchsia_driver_token::Debug::GetHostKoid>& result) {
            ASSERT_TRUE(result.ok());
            ASSERT_TRUE(result->is_error());
            ASSERT_EQ(ZX_ERR_NOT_FOUND, result->error_value());
            callback_called = true;
          });

  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(callback_called);
}

TEST(CompositeServiceOfferTest, WorkingOffer) {
  const std::string_view kServiceName = "fuchsia.service";

  auto offer = driver_manager::NodeOffer{
      .source_collection = driver_manager::Collection::kBoot,
      .transport = driver_manager::OfferTransport::ZirconTransport,
      .service_name = std::string(kServiceName),
      .source_instance_filter = std::vector<std::string>{"default", "instance-2"},
      .renamed_instances = std::vector<fdecl::NameMapping>{
          fdecl::NameMapping("instance-1", "default"),
          fdecl::NameMapping("instance-1", "instance-2"),
      },
  };
  auto new_offer = driver_manager::CreateCompositeOffer(offer, "parent_node", false);
  ASSERT_EQ(2ul, new_offer.renamed_instances.size());
  // Check that the default instance got renamed.
  ASSERT_EQ(std::string("instance-1"), new_offer.renamed_instances[0].source_name());
  ASSERT_EQ(std::string("parent_node"), new_offer.renamed_instances[0].target_name());

  // Check that a non-default instance stayed the same.
  ASSERT_EQ(std::string("instance-1"), new_offer.renamed_instances[1].source_name());
  ASSERT_EQ(std::string("instance-2"), new_offer.renamed_instances[1].target_name());

  ASSERT_EQ(2ul, new_offer.source_instance_filter.size());
  // Check that the default filter got renamed.
  ASSERT_EQ(std::string("parent_node"), new_offer.source_instance_filter[0]);

  // Check that a non-default filter stayed the same.
  ASSERT_EQ(std::string("instance-2"), new_offer.source_instance_filter[1]);
}

TEST(CompositeServiceOfferTest, WorkingOfferPrimary) {
  const std::string_view kServiceName = "fuchsia.service";

  auto offer = driver_manager::NodeOffer{
      .source_collection = driver_manager::Collection::kBoot,
      .transport = driver_manager::OfferTransport::ZirconTransport,
      .service_name = std::string(kServiceName),
      .source_instance_filter = std::vector<std::string>{"default", "instance-2"},
      .renamed_instances = std::vector<fdecl::NameMapping>{
          fdecl::NameMapping("instance-1", "default"),
          fdecl::NameMapping("instance-1", "instance-2"),
      },
  };
  auto new_offer = driver_manager::CreateCompositeOffer(offer, "parent_node", true);

  ASSERT_EQ(3ul, new_offer.renamed_instances.size());
  // Check that the default instance stayed the same (because we're primary).
  ASSERT_EQ(std::string("instance-1"), new_offer.renamed_instances[0].source_name());
  ASSERT_EQ(std::string("default"), new_offer.renamed_instances[0].target_name());

  // Check that the default instance got renamed.
  ASSERT_EQ(std::string("instance-1"), new_offer.renamed_instances[1].source_name());
  ASSERT_EQ(std::string("parent_node"), new_offer.renamed_instances[1].target_name());

  // Check that a non-default instance stayed the same.
  ASSERT_EQ(std::string("instance-1"), new_offer.renamed_instances[2].source_name());
  ASSERT_EQ(std::string("instance-2"), new_offer.renamed_instances[2].target_name());

  ASSERT_EQ(3ul, new_offer.source_instance_filter.size());
  // Check that the default filter stayed the same (because we're primary).
  EXPECT_EQ(std::string("default"), new_offer.source_instance_filter[0]);

  // Check that the default filter got renamed.
  EXPECT_EQ(std::string("parent_node"), new_offer.source_instance_filter[1]);

  // Check that a non-default filter stayed the same.
  EXPECT_EQ(std::string("instance-2"), new_offer.source_instance_filter[2]);
}

TEST(NodeTest, ToCollection) {
  async::Loop loop{&kAsyncLoopConfigNeverAttachToThread};
  constexpr char kGrandparentName[] = "grandparent";
  std::shared_ptr<Node> grandparent =
      std::make_shared<Node>(kGrandparentName, std::weak_ptr<Node>{}, nullptr, loop.dispatcher());

  constexpr char kParentName[] = "parent";
  std::shared_ptr<Node> parent =
      std::make_shared<Node>(kParentName, grandparent, nullptr, loop.dispatcher());

  constexpr char kChild1Name[] = "child1";
  std::shared_ptr<Node> child1 =
      std::make_shared<Node>(kChild1Name, parent, nullptr, loop.dispatcher());

  constexpr char kChild2Name[] = "child2";
  std::shared_ptr<Node> child2 = std::make_shared<Node>(
      kChild2Name,
      std::unordered_map<std::string, std::weak_ptr<Node>>{{"parent", parent}, {"child1", child1}},
      std::vector<std::string>{"parent", "child1"}, nullptr, loop.dispatcher(), 0);

  // Test parentless
  EXPECT_EQ(ToCollection(*grandparent, fdfw::DriverPackageType::kBoot), Collection::kBoot);
  EXPECT_EQ(ToCollection(*grandparent, fdfw::DriverPackageType::kBase), Collection::kPackage);
  EXPECT_EQ(ToCollection(*grandparent, fdfw::DriverPackageType::kCached), Collection::kFullPackage);
  EXPECT_EQ(ToCollection(*grandparent, fdfw::DriverPackageType::kUniverse),
            Collection::kFullPackage);

  // // Test single parent with grandparent collection set to none
  grandparent->set_collection(Collection::kNone);
  parent->set_collection(Collection::kNone);
  EXPECT_EQ(ToCollection(*child1, fdfw::DriverPackageType::kBoot), Collection::kBoot);
  EXPECT_EQ(ToCollection(*child1, fdfw::DriverPackageType::kBase), Collection::kPackage);
  EXPECT_EQ(ToCollection(*child1, fdfw::DriverPackageType::kCached), Collection::kFullPackage);
  EXPECT_EQ(ToCollection(*child1, fdfw::DriverPackageType::kUniverse), Collection::kFullPackage);

  grandparent->set_collection(Collection::kNone);
  parent->set_collection(Collection::kBoot);
  EXPECT_EQ(ToCollection(*child1, fdfw::DriverPackageType::kBoot), Collection::kBoot);
  EXPECT_EQ(ToCollection(*child1, fdfw::DriverPackageType::kBase), Collection::kPackage);
  EXPECT_EQ(ToCollection(*child1, fdfw::DriverPackageType::kCached), Collection::kFullPackage);
  EXPECT_EQ(ToCollection(*child1, fdfw::DriverPackageType::kUniverse), Collection::kFullPackage);

  grandparent->set_collection(Collection::kNone);
  parent->set_collection(Collection::kPackage);
  EXPECT_EQ(ToCollection(*child1, fdfw::DriverPackageType::kBoot), Collection::kPackage);
  EXPECT_EQ(ToCollection(*child1, fdfw::DriverPackageType::kBase), Collection::kPackage);
  EXPECT_EQ(ToCollection(*child1, fdfw::DriverPackageType::kCached), Collection::kFullPackage);
  EXPECT_EQ(ToCollection(*child1, fdfw::DriverPackageType::kUniverse), Collection::kFullPackage);

  grandparent->set_collection(Collection::kNone);
  parent->set_collection(Collection::kFullPackage);
  EXPECT_EQ(ToCollection(*child1, fdfw::DriverPackageType::kBoot), Collection::kFullPackage);
  EXPECT_EQ(ToCollection(*child1, fdfw::DriverPackageType::kBase), Collection::kFullPackage);
  EXPECT_EQ(ToCollection(*child1, fdfw::DriverPackageType::kCached), Collection::kFullPackage);
  EXPECT_EQ(ToCollection(*child1, fdfw::DriverPackageType::kUniverse), Collection::kFullPackage);

  // Test single parent with parent collection set to none
  grandparent->set_collection(Collection::kBoot);
  parent->set_collection(Collection::kNone);
  EXPECT_EQ(ToCollection(*child1, fdfw::DriverPackageType::kBoot), Collection::kBoot);
  EXPECT_EQ(ToCollection(*child1, fdfw::DriverPackageType::kBase), Collection::kPackage);
  EXPECT_EQ(ToCollection(*child1, fdfw::DriverPackageType::kCached), Collection::kFullPackage);
  EXPECT_EQ(ToCollection(*child1, fdfw::DriverPackageType::kUniverse), Collection::kFullPackage);

  grandparent->set_collection(Collection::kPackage);
  parent->set_collection(Collection::kNone);
  EXPECT_EQ(ToCollection(*child1, fdfw::DriverPackageType::kBoot), Collection::kPackage);
  EXPECT_EQ(ToCollection(*child1, fdfw::DriverPackageType::kBase), Collection::kPackage);
  EXPECT_EQ(ToCollection(*child1, fdfw::DriverPackageType::kCached), Collection::kFullPackage);
  EXPECT_EQ(ToCollection(*child1, fdfw::DriverPackageType::kUniverse), Collection::kFullPackage);

  grandparent->set_collection(Collection::kFullPackage);
  parent->set_collection(Collection::kNone);
  EXPECT_EQ(ToCollection(*child1, fdfw::DriverPackageType::kBoot), Collection::kFullPackage);
  EXPECT_EQ(ToCollection(*child1, fdfw::DriverPackageType::kBase), Collection::kFullPackage);
  EXPECT_EQ(ToCollection(*child1, fdfw::DriverPackageType::kCached), Collection::kFullPackage);
  EXPECT_EQ(ToCollection(*child1, fdfw::DriverPackageType::kUniverse), Collection::kFullPackage);

  // Test multi parent
  grandparent->set_collection(Collection::kNone);
  parent->set_collection(Collection::kNone);
  child1->set_collection(Collection::kNone);
  EXPECT_EQ(ToCollection(*child2, fdfw::DriverPackageType::kBoot), Collection::kBoot);
  EXPECT_EQ(ToCollection(*child2, fdfw::DriverPackageType::kBase), Collection::kPackage);
  EXPECT_EQ(ToCollection(*child2, fdfw::DriverPackageType::kCached), Collection::kFullPackage);
  EXPECT_EQ(ToCollection(*child2, fdfw::DriverPackageType::kUniverse), Collection::kFullPackage);

  grandparent->set_collection(Collection::kNone);
  parent->set_collection(Collection::kBoot);
  child1->set_collection(Collection::kNone);
  EXPECT_EQ(ToCollection(*child2, fdfw::DriverPackageType::kBoot), Collection::kBoot);
  EXPECT_EQ(ToCollection(*child2, fdfw::DriverPackageType::kBase), Collection::kPackage);
  EXPECT_EQ(ToCollection(*child2, fdfw::DriverPackageType::kCached), Collection::kFullPackage);
  EXPECT_EQ(ToCollection(*child2, fdfw::DriverPackageType::kUniverse), Collection::kFullPackage);

  grandparent->set_collection(Collection::kNone);
  parent->set_collection(Collection::kNone);
  child1->set_collection(Collection::kPackage);
  EXPECT_EQ(ToCollection(*child2, fdfw::DriverPackageType::kBoot), Collection::kPackage);
  EXPECT_EQ(ToCollection(*child2, fdfw::DriverPackageType::kBase), Collection::kPackage);
  EXPECT_EQ(ToCollection(*child2, fdfw::DriverPackageType::kCached), Collection::kFullPackage);
  EXPECT_EQ(ToCollection(*child2, fdfw::DriverPackageType::kUniverse), Collection::kFullPackage);

  grandparent->set_collection(Collection::kFullPackage);
  parent->set_collection(Collection::kFullPackage);
  child1->set_collection(Collection::kFullPackage);
  EXPECT_EQ(ToCollection(*child2, fdfw::DriverPackageType::kBoot), Collection::kFullPackage);
  EXPECT_EQ(ToCollection(*child2, fdfw::DriverPackageType::kBase), Collection::kFullPackage);
  EXPECT_EQ(ToCollection(*child2, fdfw::DriverPackageType::kCached), Collection::kFullPackage);
  EXPECT_EQ(ToCollection(*child2, fdfw::DriverPackageType::kUniverse), Collection::kFullPackage);

  // Test multi parent with one parent collection set to none
  grandparent->set_collection(Collection::kBoot);
  parent->set_collection(Collection::kNone);
  child1->set_collection(Collection::kBoot);
  EXPECT_EQ(ToCollection(*child2, fdfw::DriverPackageType::kBoot), Collection::kBoot);
  EXPECT_EQ(ToCollection(*child2, fdfw::DriverPackageType::kBase), Collection::kPackage);
  EXPECT_EQ(ToCollection(*child2, fdfw::DriverPackageType::kCached), Collection::kFullPackage);
  EXPECT_EQ(ToCollection(*child2, fdfw::DriverPackageType::kUniverse), Collection::kFullPackage);

  grandparent->set_collection(Collection::kPackage);
  parent->set_collection(Collection::kNone);
  child1->set_collection(Collection::kBoot);
  EXPECT_EQ(ToCollection(*child2, fdfw::DriverPackageType::kBoot), Collection::kPackage);
  EXPECT_EQ(ToCollection(*child2, fdfw::DriverPackageType::kBase), Collection::kPackage);
  EXPECT_EQ(ToCollection(*child2, fdfw::DriverPackageType::kCached), Collection::kFullPackage);
  EXPECT_EQ(ToCollection(*child2, fdfw::DriverPackageType::kUniverse), Collection::kFullPackage);

  grandparent->set_collection(Collection::kFullPackage);
  parent->set_collection(Collection::kNone);
  child1->set_collection(Collection::kBoot);
  EXPECT_EQ(ToCollection(*child2, fdfw::DriverPackageType::kBoot), Collection::kFullPackage);
  EXPECT_EQ(ToCollection(*child2, fdfw::DriverPackageType::kBase), Collection::kFullPackage);
  EXPECT_EQ(ToCollection(*child2, fdfw::DriverPackageType::kCached), Collection::kFullPackage);
  EXPECT_EQ(ToCollection(*child2, fdfw::DriverPackageType::kUniverse), Collection::kFullPackage);
}

// Verify that attempting to start a colocated driver on a node with a torn-down
// driver host fails gracefully.
TEST_P(DriverRunnerTest, ColocateAfterDriverHostTeardownFails) {
  SetupDriverRunner();

  // Start the root driver.
  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  PrepareRealmForSecondDriverComponentStart();
  std::shared_ptr<CreatedChild> child =
      root_driver->driver->AddChild("second", /*owned=*/false, /*expect_error=*/false);
  EXPECT_TRUE(RunLoopUntilIdle());

  // Simulates a driver_host process closing its DriverHost channel.
  CloseDriverHostBindings();
  RunLoopUntilIdle();

  // Attempt to start the colocated second driver, expecting the start to fail.
  auto [driver, controller] =
      StartDriver("dev.second", {
                                    .url = second_driver_url,
                                    .binary = second_driver_binary,
                                    .colocate = true,
                                    .close = true,
                                    .use_dynamic_linker = use_dynamic_linker(),
                                });

  // Verify that the controller channel is closed because the start failed.
  zx_signals_t pending;
  EXPECT_EQ(controller.channel().wait_one(ZX_CHANNEL_PEER_CLOSED, zx::deadline_after(zx::sec(5)),
                                          &pending),
            ZX_OK);
  EXPECT_TRUE(pending & ZX_CHANNEL_PEER_CLOSED);
}

TEST_P(DriverRunnerTest, NodeManagerAddNodeWithDependency) {
  SetupDriverRunner();

  // Start the root driver.
  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  // 1. Provide a resource on the root node.
  fuchsia_driver_framework::NodeProperty2 prop{{
      .key = "my_key",
      .value = fuchsia_driver_framework::NodePropertyValue::WithStringValue("my_val"),
  }};
  fuchsia_driver_framework::ResourceArgs resource_args({
      .name = "my_resource",
      .properties = std::vector<fuchsia_driver_framework::NodeProperty2>{std::move(prop)},
      .offers = std::vector<fuchsia_driver_framework::Offer>(),
  });

  auto endpoints = fidl::Endpoints<fuchsia_driver_framework::ResourceController>::Create();
  bool provide_resource_called = false;
  root_driver->driver->node()
      ->ProvideResource({std::move(resource_args), std::move(endpoints.server)})
      .Then([&provide_resource_called](auto& result) {
        ASSERT_TRUE(result.is_ok());
        provide_resource_called = true;
      });
  EXPECT_TRUE(RunLoopUntilIdle());
  ASSERT_TRUE(provide_resource_called);

  // 2. Connect to the NodeManager protocol.
  fidl::Endpoints<fuchsia_driver_framework::NodeManager> nm_endpoints =
      fidl::Endpoints<fuchsia_driver_framework::NodeManager>::Create();
  fidl::BindServer(dispatcher(), std::move(nm_endpoints.server), &driver_runner());
  auto nm_client = fidl::WireClient<fuchsia_driver_framework::NodeManager>(
      std::move(nm_endpoints.client), dispatcher());

  // 3. Construct a Node2 that depends on our provided resource.
  fuchsia_driver_framework::ResourceProperty prop2(
      "my_key", fuchsia_driver_framework::ResourcePropertyValue::WithStringValue("my_val"));

  fuchsia_driver_framework::Selector selector;
  selector.include_properties() =
      std::vector<fuchsia_driver_framework::ResourceProperty>{std::move(prop2)};

  fuchsia_driver_framework::Dependency dep;
  dep.selector() = std::move(selector);

  fuchsia_driver_framework::Node2 node2;
  node2.name() = "composite_node_2";
  node2.dependencies() = std::vector<fuchsia_driver_framework::Dependency>{std::move(dep)};

  auto controller_endpoints = fidl::Endpoints<fuchsia_driver_framework::NodeController>::Create();
  auto node_endpoints = fidl::Endpoints<fuchsia_driver_framework::Node>::Create();

  fidl::Arena arena;
  bool add_node_called = false;
  nm_client
      ->AddNode(fidl::ToWire(arena, node2), std::move(controller_endpoints.server),
                std::move(node_endpoints.server))
      .Then([&add_node_called](auto& result) {
        ASSERT_TRUE(result.ok());
        ASSERT_FALSE(result->is_error());
        add_node_called = true;
      });
  EXPECT_TRUE(RunLoopUntilIdle());
  ASSERT_TRUE(add_node_called);

  static_cast<driver_manager::NodeManager&>(driver_runner()).TryResolvePendingNodes();
  RunLoopUntilIdle();

  // 4. Verify that the composite node was instantiated in the topology as a child of the root node
  // (owner of the resource).
  bool found = false;
  for (const auto& child : driver_runner().root_node()->children()) {
    if (child->name() == "composite_node_2") {
      found = true;
      break;
    }
  }
  EXPECT_TRUE(found);
}

TEST_P(DriverRunnerTest, NodeManagerAddNodeMatchedToDriver) {
  FakeDriverIndex driver_index(
      dispatcher(),
      [](auto args) -> zx::result<FakeDriverIndex::MatchResult> {
        return zx::error(ZX_ERR_NOT_FOUND);
      },
      [](fidl::AnyArena& arena,
         auto args) -> zx::result<fuchsia_driver_framework::wire::CompositeDriverMatch> {
        auto driver_info = fuchsia_driver_framework::wire::DriverInfo::Builder(arena)
                               .url(arena, "fuchsia-boot:///#meta/composite-driver.cm")
                               .colocate(true)
                               .package_type(fdfw::DriverPackageType::kBoot)
                               .Build();
        auto composite_driver = fuchsia_driver_framework::wire::CompositeDriverInfo::Builder(arena)
                                    .composite_name(arena, "test-composite")
                                    .driver_info(driver_info)
                                    .Build();

        auto parent_names = fidl::VectorView<fidl::StringView>(arena, 1);
        parent_names[0] = fidl::StringView(arena, "my_resource");

        auto match = fuchsia_driver_framework::wire::CompositeDriverMatch::Builder(arena)
                         .composite_driver(composite_driver)
                         .parent_names(parent_names)
                         .primary_parent_index(0)
                         .Build();
        return zx::ok(match);
      });

  SetupDriverRunner(std::move(driver_index));

  // Start the root driver.
  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  // 1. Provide a resource on the root node.
  fuchsia_driver_framework::NodeProperty2 prop{{
      .key = "my_key",
      .value = fuchsia_driver_framework::NodePropertyValue::WithStringValue("my_val"),
  }};
  fuchsia_driver_framework::ResourceArgs resource_args({
      .name = "my_resource",
      .properties = std::vector<fuchsia_driver_framework::NodeProperty2>{std::move(prop)},
      .offers = std::vector<fuchsia_driver_framework::Offer>(),
  });

  auto endpoints = fidl::Endpoints<fuchsia_driver_framework::ResourceController>::Create();
  bool provide_resource_called = false;
  root_driver->driver->node()
      ->ProvideResource({std::move(resource_args), std::move(endpoints.server)})
      .Then([&provide_resource_called](auto& result) {
        ASSERT_TRUE(result.is_ok());
        provide_resource_called = true;
      });
  EXPECT_TRUE(RunLoopUntilIdle());
  ASSERT_TRUE(provide_resource_called);

  // 2. Connect to the NodeManager protocol.
  fidl::Endpoints<fuchsia_driver_framework::NodeManager> nm_endpoints =
      fidl::Endpoints<fuchsia_driver_framework::NodeManager>::Create();
  fidl::BindServer(dispatcher(), std::move(nm_endpoints.server), &driver_runner());
  auto nm_client = fidl::WireClient<fuchsia_driver_framework::NodeManager>(
      std::move(nm_endpoints.client), dispatcher());

  // 3. Construct a Node2 that depends on our provided resource.
  fuchsia_driver_framework::ResourceProperty prop2(
      "my_key", fuchsia_driver_framework::ResourcePropertyValue::WithStringValue("my_val"));

  fuchsia_driver_framework::Selector selector;
  selector.include_properties() =
      std::vector<fuchsia_driver_framework::ResourceProperty>{std::move(prop2)};

  fuchsia_driver_framework::Dependency dep;
  dep.selector() = std::move(selector);

  fuchsia_driver_framework::Node2 node2;
  node2.name() = "composite_node_2";
  node2.dependencies() = std::vector<fuchsia_driver_framework::Dependency>{std::move(dep)};

  auto controller_endpoints = fidl::Endpoints<fuchsia_driver_framework::NodeController>::Create();

  PrepareRealmForDriverComponentStart("dev.composite_node_2",
                                      "fuchsia-boot:///#meta/composite-driver.cm");

  auto composite_driver_config = kDefaultCompositeDriverPkgConfig;
  std::string binary = std::string(composite_driver_config.main_module.open_path);
  StartDriverHandler start_handler = [this, binary](TestDriver* driver,
                                                    fdfw::DriverStartArgs start_args) {
    ValidateProgram(start_args.program(), binary, "true", "false", "false");
  };

  fidl::Arena arena;
  bool add_node_called = false;
  // Node ref is invalid so it matches a driver.
  nm_client->AddNode(fidl::ToWire(arena, node2), std::move(controller_endpoints.server), {})
      .Then([&add_node_called](auto& result) {
        ASSERT_TRUE(result.ok());
        ASSERT_FALSE(result->is_error());
        add_node_called = true;
      });
  EXPECT_TRUE(RunLoopUntilIdle());
  ASSERT_TRUE(add_node_called);

  auto composite_driver =
      StartDriverWithConfig("dev.composite_node_2",
                            {
                                .url = "fuchsia-boot:///#meta/composite-driver.cm",
                                .binary = binary,
                                .colocate = true,
                                .use_dynamic_linker = use_dynamic_linker(),
                            },
                            std::move(start_handler), composite_driver_config);
  ServeStopListener(std::move(composite_driver.controller));

  // 4. Verify that the composite node was instantiated in the topology as a child of the root node
  // (owner of the resource).
  bool found = false;
  for (const auto& child : driver_runner().root_node()->children()) {
    if (child->name() == "composite_node_2") {
      found = true;
      break;
    }
  }
  EXPECT_TRUE(found);
}

TEST_P(DriverRunnerTest, NodeManagerAddNodeMissingSelector) {
  SetupDriverRunner();

  // Start the root driver.
  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  // Connect to the NodeManager protocol.
  fidl::Endpoints<fuchsia_driver_framework::NodeManager> nm_endpoints =
      fidl::Endpoints<fuchsia_driver_framework::NodeManager>::Create();
  fidl::BindServer(dispatcher(), std::move(nm_endpoints.server), &driver_runner());
  auto nm_client = fidl::WireClient<fuchsia_driver_framework::NodeManager>(
      std::move(nm_endpoints.client), dispatcher());

  // Construct a Node2 that has a dependency but without a selector.
  fuchsia_driver_framework::Dependency dep;
  // Note: we do NOT set dep.selector().

  fuchsia_driver_framework::Node2 node2;
  node2.name() = "invalid_node";
  node2.dependencies() = std::vector<fuchsia_driver_framework::Dependency>{std::move(dep)};

  auto controller_endpoints = fidl::Endpoints<fuchsia_driver_framework::NodeController>::Create();
  auto node_endpoints = fidl::Endpoints<fuchsia_driver_framework::Node>::Create();

  fidl::Arena arena;
  bool add_node_called = false;
  nm_client
      ->AddNode(fidl::ToWire(arena, node2), std::move(controller_endpoints.server),
                std::move(node_endpoints.server))
      .Then([&add_node_called](auto& result) {
        ASSERT_TRUE(result.ok());
        ASSERT_TRUE(result->is_error());
        EXPECT_EQ(fuchsia_driver_framework::NodeError::kUnsupportedArgs, result->error_value());
        add_node_called = true;
      });
  EXPECT_TRUE(RunLoopUntilIdle());
  ASSERT_TRUE(add_node_called);
}

TEST_P(DriverRunnerTest, NodeManagerAddNodeInvalidOffer) {
  SetupDriverRunner();

  // Start the root driver.
  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  // Connect to the NodeManager protocol.
  fidl::Endpoints<fuchsia_driver_framework::NodeManager> nm_endpoints =
      fidl::Endpoints<fuchsia_driver_framework::NodeManager>::Create();
  fidl::BindServer(dispatcher(), std::move(nm_endpoints.server), &driver_runner());
  auto nm_client = fidl::WireClient<fuchsia_driver_framework::NodeManager>(
      std::move(nm_endpoints.client), dispatcher());

  // Construct a Node2 that has a dependency with an invalid offer (using Service with mismatched
  // target/source name).
  fuchsia_driver_framework::Offer offer = fuchsia_driver_framework::Offer::WithZirconTransport(
      fuchsia_component_decl::Offer::WithService(fdecl::OfferService({
          .source_name = "fuchsia.package.Service",
          .target_name = "fuchsia.package.Renamed",
      })));

  fuchsia_driver_framework::Selector selector;
  selector.offers() = std::vector<fuchsia_driver_framework::Offer>{std::move(offer)};

  fuchsia_driver_framework::Dependency dep;
  dep.selector() = std::move(selector);

  fuchsia_driver_framework::Node2 node2;
  node2.name() = "invalid_node";
  node2.dependencies() = std::vector<fuchsia_driver_framework::Dependency>{std::move(dep)};

  auto controller_endpoints = fidl::Endpoints<fuchsia_driver_framework::NodeController>::Create();
  auto node_endpoints = fidl::Endpoints<fuchsia_driver_framework::Node>::Create();

  fidl::Arena arena;
  bool add_node_called = false;
  nm_client
      ->AddNode(fidl::ToWire(arena, node2), std::move(controller_endpoints.server),
                std::move(node_endpoints.server))
      .Then([&add_node_called](auto& result) {
        ASSERT_TRUE(result.ok());
        ASSERT_TRUE(result->is_error());
        EXPECT_EQ(fuchsia_driver_framework::NodeError::kUnsupportedArgs, result->error_value());
        add_node_called = true;
      });
  EXPECT_TRUE(RunLoopUntilIdle());
  ASSERT_TRUE(add_node_called);
}

TEST_P(DriverRunnerTest, LeaseAllDriversForShutdown) {
  auto cleanup = fit::defer([this]() { realm().ClearCreateChildHandlers(); });

  // Create endpoints for Topology.
  auto topology_endpoints = fidl::Endpoints<fuchsia_power_broker::Topology>::Create();

  // Initialize the TestTopology server on the dispatcher.
  TestTopology test_topology(dispatcher());
  test_topology.Bind(std::move(topology_endpoints.server));

  // Create endpoints for CpuElementManager.
  auto cpu_endpoints = fidl::Endpoints<fuchsia_power_system::CpuElementManager>::Create();

  // Initialize the TestCpuElementManager server on the dispatcher.
  TestCpuElementManager test_cpu_element_manager(dispatcher());
  test_cpu_element_manager.Bind(std::move(cpu_endpoints.server));

  // Initialize DriverRunner with power enabled and the topology client endpoint.
  SetupDriverRunnerWithPower(std::move(topology_endpoints.client), std::move(cpu_endpoints.client));

  // Start the root driver.
  auto root_driver = StartRootDriver(true);
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  // Add a child node.
  PrepareRealmForSecondDriverComponentStart();
  std::shared_ptr<CreatedChild> child = root_driver->driver->AddChild("second", false, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  // Start the second driver so the child node is bound.
  bool did_bind = false;
  child->node_controller.value()->WaitForDriver().Then(
      [&did_bind](fidl::Result<fuchsia_driver_framework::NodeController::WaitForDriver>& result) {
        if (result.is_ok() && result.value().driver_started_node_token().has_value()) {
          did_bind = true;
          return;
        }
        ZX_ASSERT_MSG(false, "WaitForDriver failed");
      });
  auto [driver, controller] = StartSecondDriver("dev.second", false, false, false, {}, true);
  EXPECT_TRUE(did_bind);

  // Call LeaseStatecontrolShutdown.
  bool lease_completed = false;
  driver_runner().LeaseAllDriversForShutdown([&lease_completed]() { lease_completed = true; });

  // Run the loop until all async work is done.
  EXPECT_TRUE(RunLoopUntilIdle());

  // Verify that the callback was called.
  EXPECT_TRUE(lease_completed);

  // Verify that 2 lease requests were made (one for root, one for second).
  EXPECT_EQ(2u, test_topology.lease_requests().size());

  // Clean up.
  ServeStopListener(std::move(controller));
  StopDriverComponent(std::move(root_driver->controller));
}

TEST_P(DriverRunnerTest, DriverDevelopmentRunHealthCheck) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());
  root_driver->driver->SetHealthCheckHandler(
      [](const fdfw::HealthCheckRequest& req)
          -> fit::result<fdfw::HealthCheckError, fdfw::HealthCheckResponse> {
        return fit::ok(fdfw::HealthCheckResponse{{
            .conditions = {{{{
                .status = fdfw::HealthStatus::kDegraded,
                .reason_code = "DEV_SERVICE_OK",
            }}}},
        }});
      });
  auto unbound_child = root_driver->driver->AddChild("unbound_child", false, false);

  driver_manager::DriverDevelopmentService service(driver_runner(), dispatcher());
  auto [client_end, server_end] = fidl::Endpoints<fuchsia_driver_development::Manager>::Create();
  fidl::BindServer(dispatcher(), std::move(server_end), &service);
  fidl::WireClient<fuchsia_driver_development::Manager> client(std::move(client_end), dispatcher());

  auto req = fuchsia_driver_framework::wire::HealthCheckRequest::kFast;

  auto expect_ok = [&](std::string_view target) {
    SCOPED_TRACE(target);
    bool called = false;
    client->RunHealthCheck(fidl::StringView::FromExternal(target), req)
        .ThenExactlyOnce(
            [&called](fidl::WireUnownedResult<fuchsia_driver_development::Manager::RunHealthCheck>&
                          result) {
              ASSERT_TRUE(result.ok());
              ASSERT_TRUE(result->is_ok());
              ASSERT_EQ(1u, result->value()->conditions().size());
              EXPECT_EQ(fuchsia_driver_framework::wire::HealthStatus::kDegraded,
                        result->value()->conditions()[0].status());
              EXPECT_EQ("DEV_SERVICE_OK", result->value()->conditions()[0].reason_code().get());
              called = true;
            });
    EXPECT_TRUE(RunLoopUntilIdle());
    EXPECT_TRUE(called);
  };
  auto expect_error = [&](std::string_view target,
                          fuchsia_driver_framework::wire::HealthCheckError expected) {
    SCOPED_TRACE(target);
    bool called = false;
    client->RunHealthCheck(fidl::StringView::FromExternal(target), req)
        .ThenExactlyOnce(
            [&called,
             expected](fidl::WireUnownedResult<fuchsia_driver_development::Manager::RunHealthCheck>&
                           result) {
              ASSERT_TRUE(result.ok());
              ASSERT_TRUE(result->is_error());
              EXPECT_EQ(expected, result->error_value());
              called = true;
            });
    EXPECT_TRUE(RunLoopUntilIdle());
    EXPECT_TRUE(called);
  };

  // The root node's component moniker is "root" and its topological path is "dev".
  expect_ok("root");
  expect_ok("dev");

  // An unbound node exists in the topology but has no running driver, so it returns INVALID_STATE.
  expect_error("dev.unbound_child",
               fuchsia_driver_framework::wire::HealthCheckError::kInvalidState);
  expect_error("dev/unbound_child",
               fuchsia_driver_framework::wire::HealthCheckError::kInvalidState);

  // Unknown monikers and partial matches (such as a driver URL substring) return NOT_FOUND.
  expect_error("root-driver.cm", fuchsia_driver_framework::wire::HealthCheckError::kNotFound);
  expect_error("nonexistent_node", fuchsia_driver_framework::wire::HealthCheckError::kNotFound);

  StopDriverComponent(std::move(root_driver->controller));
}

TEST_P(DriverRunnerTest, DriverDevelopmentGetNodeInfoDisambiguator) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  // Populate DriverHostComponent's cached process_info_ asynchronously before GetNodeInfo(), which
  // otherwise calls GetProcessKoid() synchronously on the same single-threaded test dispatcher as
  // TestDriverHost.
  auto& node_token = root_driver->driver->node_token();
  ASSERT_TRUE(node_token.has_value());
  zx::event token_copy;
  ASSERT_EQ(ZX_OK, node_token->duplicate(ZX_RIGHT_SAME_RIGHTS, &token_copy));
  auto debug_client = fidl::WireClient<fuchsia_driver_token::Debug>(ConnectToDebug(), dispatcher());
  auto koid_cached = std::make_shared<bool>(false);
  debug_client->GetHostKoid(std::move(token_copy))
      .ThenExactlyOnce(
          [koid_cached](fidl::WireUnownedResult<fuchsia_driver_token::Debug::GetHostKoid>& result) {
            ASSERT_TRUE(result.ok());
            ASSERT_TRUE(result->is_ok());
            *koid_cached = true;
          });
  EXPECT_TRUE(RunLoopUntilIdle());
  ASSERT_TRUE(*koid_cached);

  auto child_colon = root_driver->driver->AddChild("dev:0", false, false);
  auto child_dot = root_driver->driver->AddChild("dev.0", false, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  std::shared_ptr<Node> colon_node;
  std::shared_ptr<Node> dot_node;
  for (const auto& child : driver_runner().root_node()->children()) {
    if (child->name() == "dev:0") {
      colon_node = child;
    } else if (child->name() == "dev.0") {
      dot_node = child;
    }
  }
  ASSERT_NE(nullptr, colon_node);
  ASSERT_NE(nullptr, dot_node);
  ASSERT_EQ("dev.dev_0", colon_node->MakeComponentMoniker());
  ASSERT_EQ("dev.dev_0", dot_node->MakeComponentMoniker());
  ASSERT_NE(colon_node->MakeDisambiguator(), dot_node->MakeDisambiguator());

  driver_manager::DriverDevelopmentService service(driver_runner(), dispatcher());
  auto [client_end, server_end] = fidl::Endpoints<fuchsia_driver_development::Manager>::Create();
  fidl::ServerBinding<fuchsia_driver_development::Manager> binding(
      dispatcher(), std::move(server_end), &service, fidl::kIgnoreBindingClosure);
  fidl::WireClient<fuchsia_driver_development::Manager> client(std::move(client_end), dispatcher());

  auto [iter_client_end, iter_server_end] =
      fidl::Endpoints<fuchsia_driver_development::NodeInfoIterator>::Create();
  ASSERT_TRUE(client->GetNodeInfo({}, std::move(iter_server_end), /*exact_match=*/false).ok());

  std::vector<fuchsia_driver_development::NodeInfo> infos;
  bool done = false;
  fidl::WireClient<fuchsia_driver_development::NodeInfoIterator> iter_client(
      std::move(iter_client_end), dispatcher());
  while (!done) {
    auto batch_received = std::make_shared<bool>(false);
    iter_client->GetNext().ThenExactlyOnce(
        [&infos, &done, batch_received](
            fidl::WireUnownedResult<fuchsia_driver_development::NodeInfoIterator::GetNext>&
                result) {
          ASSERT_TRUE(result.ok());
          if (result->nodes.empty()) {
            done = true;
          } else {
            for (const auto& node : result->nodes) {
              infos.push_back(fidl::ToNatural(node));
            }
          }
          *batch_received = true;
        });
    EXPECT_TRUE(RunLoopUntilIdle());
    ASSERT_TRUE(*batch_received);
  }

  ASSERT_EQ(3u, infos.size());
  std::optional<std::string> root_disambiguator;
  std::vector<std::string> colliding_disambiguators;
  for (const auto& info : infos) {
    ASSERT_TRUE(info.moniker().has_value());
    ASSERT_TRUE(info.disambiguator().has_value());
    EXPECT_FALSE(info.disambiguator()->empty());
    if (*info.moniker() == "root") {
      root_disambiguator = *info.disambiguator();
    } else if (*info.moniker() == "dev.dev_0") {
      colliding_disambiguators.push_back(*info.disambiguator());
    } else {
      FAIL() << "Unexpected node moniker: " << *info.moniker();
    }
  }
  ASSERT_TRUE(root_disambiguator.has_value());
  EXPECT_EQ(driver_runner().root_node()->MakeDisambiguator(), *root_disambiguator);
  EXPECT_THAT(colliding_disambiguators,
              testing::UnorderedElementsAre(colon_node->MakeDisambiguator(),
                                            dot_node->MakeDisambiguator()));

  StopDriverComponent(std::move(root_driver->controller));
}

TEST_P(DriverRunnerTest, DriverDevelopmentStartSuspendSession) {
  auto cleanup = fit::defer([this]() { realm().ClearCreateChildHandlers(); });

  auto topology_endpoints = fidl::Endpoints<fuchsia_power_broker::Topology>::Create();
  TestTopology test_topology(dispatcher());
  test_topology.Bind(std::move(topology_endpoints.server));

  auto cpu_endpoints = fidl::Endpoints<fuchsia_power_system::CpuElementManager>::Create();
  TestCpuElementManager test_cpu_element_manager(dispatcher());
  test_cpu_element_manager.Bind(std::move(cpu_endpoints.server));

  SetupDriverRunnerWithPower(std::move(topology_endpoints.client), std::move(cpu_endpoints.client));

  auto root_driver = StartRootDriver(/*suspend_enabled=*/true);
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  PrepareRealmForSecondDriverComponentStart();
  std::shared_ptr<CreatedChild> child = root_driver->driver->AddChild("second", false, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  auto did_bind = std::make_shared<bool>(false);
  child->node_controller.value()->WaitForDriver().Then(
      [did_bind](fidl::Result<fuchsia_driver_framework::NodeController::WaitForDriver>& result) {
        if (result.is_ok() && result.value().driver_started_node_token().has_value()) {
          *did_bind = true;
          return;
        }
        ZX_ASSERT_MSG(false, "WaitForDriver failed");
      });
  auto [driver, controller] = StartSecondDriver("dev.second", false, false, false, {}, true);
  EXPECT_TRUE(*did_bind);

  std::shared_ptr<Node> second_node;
  for (const auto& n : driver_runner().root_node()->children()) {
    if (n->name() == "second") {
      second_node = n;
      break;
    }
  }
  ASSERT_NE(nullptr, second_node);

  driver_runner().BootupDoneForTesting();
  test_topology.SetAllDriversLevel(1);
  EXPECT_TRUE(RunLoopUntilIdle());

  zx::event root_power_token = driver_runner().root_node()->DuplicatePowerToken();
  zx::event second_power_token = second_node->DuplicatePowerToken();
  ASSERT_TRUE(root_power_token.is_valid());
  ASSERT_TRUE(second_power_token.is_valid());
  ASSERT_TRUE(test_topology.element_control().HasDependencyOn(second_power_token));
  ASSERT_FALSE(test_topology.element_control().HasDependencyOn(root_power_token));

  driver_manager::DriverDevelopmentService service(driver_runner(), dispatcher());
  auto [client_end, server_end] = fidl::Endpoints<fuchsia_driver_development::Manager>::Create();
  fidl::ServerBinding<fuchsia_driver_development::Manager> binding(
      dispatcher(), std::move(server_end), &service, fidl::kIgnoreBindingClosure);
  fidl::WireClient<fuchsia_driver_development::Manager> client(std::move(client_end), dispatcher());

  auto start_suspend = [&](fidl::AnyArena& arena, std::string_view moniker,
                           std::optional<std::string_view> disambiguator,
                           zx::eventpair* out_client_token) -> zx::result<> {
    zx::eventpair client_token, server_token;
    EXPECT_EQ(ZX_OK, zx::eventpair::create(0, &client_token, &server_token));
    auto builder = fuchsia_driver_development::wire::NodeTarget::Builder(arena).moniker(
        fidl::StringView::FromExternal(moniker));
    if (disambiguator.has_value()) {
      builder.disambiguator(fidl::StringView::FromExternal(*disambiguator));
    }
    auto call_result = std::make_shared<std::optional<zx::result<>>>();
    client->StartSuspendSession(builder.Build(), std::move(server_token))
        .ThenExactlyOnce(
            [call_result](
                fidl::WireUnownedResult<fuchsia_driver_development::Manager::StartSuspendSession>&
                    result) {
              ASSERT_TRUE(result.ok());
              if (result->is_ok()) {
                *call_result = zx::ok();
              } else {
                *call_result = zx::error(result->error_value());
              }
            });
    EXPECT_TRUE(RunLoopUntilIdle());
    EXPECT_TRUE(call_result->has_value());
    if (*call_result && (*call_result)->is_ok()) {
      *out_client_token = std::move(client_token);
    }
    return call_result->value_or(zx::error(ZX_ERR_INTERNAL));
  };

  // 1. Target by moniker only (optional disambiguator omitted).
  {
    fidl::Arena arena;
    zx::eventpair client_token;
    zx::result<> res = start_suspend(arena, "dev.second", std::nullopt, &client_token);
    EXPECT_EQ(ZX_OK, res.status_value());
    EXPECT_FALSE(test_topology.element_control().HasDependencyOn(second_power_token));
    EXPECT_TRUE(test_topology.element_control().HasDependencyOn(root_power_token));

    client_token.reset();
    EXPECT_TRUE(RunLoopUntilIdle());
    EXPECT_TRUE(test_topology.element_control().HasDependencyOn(second_power_token));
    EXPECT_FALSE(test_topology.element_control().HasDependencyOn(root_power_token));
  }

  // 2. Mismatched disambiguator verifies DriverDevelopmentService forwards disambiguator over
  // FIDL instead of dropping it.
  {
    fidl::Arena arena;
    zx::eventpair client_token;
    std::string wrong_disambiguator = second_node->MakeDisambiguator() == "0000000000000000"
                                          ? "1111111111111111"
                                          : "0000000000000000";
    zx::result<> res = start_suspend(arena, "dev.second", wrong_disambiguator, &client_token);
    EXPECT_EQ(ZX_ERR_NOT_FOUND, res.status_value());
    EXPECT_TRUE(test_topology.element_control().HasDependencyOn(second_power_token));
    EXPECT_FALSE(test_topology.element_control().HasDependencyOn(root_power_token));
  }

  // 3. Matching disambiguator succeeds and resumes cleanly when the token is dropped.
  {
    fidl::Arena arena;
    zx::eventpair client_token;
    std::string disambiguator = second_node->MakeDisambiguator();
    zx::result<> res = start_suspend(arena, "dev.second", disambiguator, &client_token);
    EXPECT_EQ(ZX_OK, res.status_value());
    EXPECT_FALSE(test_topology.element_control().HasDependencyOn(second_power_token));
    EXPECT_TRUE(test_topology.element_control().HasDependencyOn(root_power_token));

    client_token.reset();
    EXPECT_TRUE(RunLoopUntilIdle());
    EXPECT_TRUE(test_topology.element_control().HasDependencyOn(second_power_token));
    EXPECT_FALSE(test_topology.element_control().HasDependencyOn(root_power_token));
  }

  ServeStopListener(std::move(controller));
  StopDriverComponent(std::move(root_driver->controller));
}

TEST_P(DriverRunnerTest, InspectHealthChecks) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());
  root_driver->driver->SetHealthCheckHandler(
      [](const fdfw::HealthCheckRequest& req)
          -> fit::result<fdfw::HealthCheckError, fdfw::HealthCheckResponse> {
        return fit::ok(fdfw::HealthCheckResponse{{
            .diagnostics = std::vector<fdfw::HealthDiagnosticItem>{
                {{.key = "pipe", .value = fdfw::HealthDiagnosticValue::WithStringValue("stalled")}},
                {{.key = "drift", .value = fdfw::HealthDiagnosticValue::WithIntValue(-12)}},
                {{.key = "frames", .value = fdfw::HealthDiagnosticValue::WithUintValue(42u)}},
                {{.key = "locked", .value = fdfw::HealthDiagnosticValue::WithBoolValue(false)}},
                {{.key = "last_vsync",
                  .value = fdfw::HealthDiagnosticValue::WithTimestamp(zx::time_boot(123456789))}},
            },
            .conditions = std::vector<fdfw::HealthCondition>{
                {{
                    .status = fdfw::HealthStatus::kUnhealthy,
                    .reason_code = "VSYNC_STALLED",
                    .message = "No VSYNC interrupt in 500ms",
                    .diagnostics = std::vector<fdfw::HealthDiagnosticItem>{
                        {{.key = "stall_ms",
                          .value = fdfw::HealthDiagnosticValue::WithUintValue(500u)}},
                    },
                    .first_observed = zx::time_boot(1000),
                    .last_observed = zx::time_boot(2000),
                    .occurrence_count = 3,
                }},
                {{
                    .status = fdfw::HealthStatus::kDegraded,
                    .reason_code = "TE_JITTER",
                }},
            },
        }});
      });

  auto read_hc_inspect = [this]() -> inspect::Hierarchy {
    class FakeHcContext : public fpromise::context {
     public:
      fpromise::executor* executor() const override { return nullptr; }
      fpromise::suspended_task suspend_task() override { return fpromise::suspended_task(); }
    } context;
    // Also verify the lazy "health_checks" node registered on the component inspector.
    auto full = inspect::ReadFromInspector(inspector_.inspector())(context).take_value();
    EXPECT_NE(nullptr, full.GetByPath({"health_checks"}));
    auto inspector = driver_runner().InspectHealthChecks()(context).take_value();
    return inspect::ReadFromInspector(inspector)(context).take_value();
  };

  // Before running a health check, InspectHealthChecks() has no child nodes.
  {
    auto hierarchy = read_hc_inspect();
    EXPECT_TRUE(hierarchy.children().empty());
  }

  auto req = fuchsia_driver_framework::HealthCheckRequest::kFast;
  bool hc_done = false;
  driver_runner().root_node()->RunHealthCheck(req, [&hc_done](auto result) {
    ASSERT_TRUE(result.is_ok());
    hc_done = true;
  });
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(hc_done);

  {
    auto hierarchy = read_hc_inspect();
    const auto* root_node = hierarchy.GetByPath({"root"});
    ASSERT_NE(nullptr, root_node);
    EXPECT_EQ("UNHEALTHY",
              root_node->node().get_property<inspect::StringPropertyValue>("status")->value());
    EXPECT_EQ(nullptr, root_node->node().get_property<inspect::StringPropertyValue>("error"));
    EXPECT_EQ("FAST",
              root_node->node().get_property<inspect::StringPropertyValue>("level")->value());
    EXPECT_NE(nullptr,
              root_node->node().get_property<inspect::IntPropertyValue>("last_check_monotonic_ns"));
    EXPECT_EQ(root_driver_url,
              root_node->node().get_property<inspect::StringPropertyValue>("driver_url")->value());
    EXPECT_EQ(
        1u, root_node->node().get_property<inspect::UintPropertyValue>("unhealthy_count")->value());
    EXPECT_EQ(
        0u, root_node->node().get_property<inspect::UintPropertyValue>("recovered_count")->value());

    const auto* hist_0 = hierarchy.GetByPath({"root", "history", "0"});
    ASSERT_NE(nullptr, hist_0);
    EXPECT_EQ("UNHEALTHY",
              hist_0->node().get_property<inspect::StringPropertyValue>("status")->value());
    EXPECT_EQ("FAST", hist_0->node().get_property<inspect::StringPropertyValue>("level")->value());
    EXPECT_EQ("VSYNC_STALLED",
              hist_0->node().get_property<inspect::StringPropertyValue>("reason_code")->value());

    const auto* diag_node = hierarchy.GetByPath({"root", "diagnostics"});
    ASSERT_NE(nullptr, diag_node);
    EXPECT_EQ("stalled",
              diag_node->node().get_property<inspect::StringPropertyValue>("pipe")->value());
    EXPECT_EQ(-12, diag_node->node().get_property<inspect::IntPropertyValue>("drift")->value());
    EXPECT_EQ(42u, diag_node->node().get_property<inspect::UintPropertyValue>("frames")->value());
    EXPECT_EQ(false, diag_node->node().get_property<inspect::BoolPropertyValue>("locked")->value());
    EXPECT_EQ(123456789,
              diag_node->node().get_property<inspect::IntPropertyValue>("last_vsync")->value());

    // Both conditions are published under "conditions", keyed by reason code.
    const auto* vsync_node = hierarchy.GetByPath({"root", "conditions", "VSYNC_STALLED"});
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
        hierarchy.GetByPath({"root", "conditions", "VSYNC_STALLED", "diagnostics"});
    ASSERT_NE(nullptr, vsync_diag);
    EXPECT_EQ(500u,
              vsync_diag->node().get_property<inspect::UintPropertyValue>("stall_ms")->value());

    const auto* jitter_node = hierarchy.GetByPath({"root", "conditions", "TE_JITTER"});
    ASSERT_NE(nullptr, jitter_node);
    EXPECT_EQ("DEGRADED",
              jitter_node->node().get_property<inspect::StringPropertyValue>("status")->value());
    EXPECT_EQ(nullptr, jitter_node->node().get_property<inspect::StringPropertyValue>("message"));
  }

  // A "no information" error (UNAVAILABLE) does not replace the informative UNHEALTHY record.
  root_driver->driver->SetHealthCheckHandler(
      [](const fdfw::HealthCheckRequest& req)
          -> fit::result<fdfw::HealthCheckError, fdfw::HealthCheckResponse> {
        return fit::error(fdfw::HealthCheckError::kUnavailable);
      });
  hc_done = false;
  driver_runner().root_node()->RunHealthCheck(req, [&hc_done](auto result) {
    ASSERT_TRUE(result.is_error());
    hc_done = true;
  });
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(hc_done);
  {
    auto hierarchy = read_hc_inspect();
    const auto* root_node = hierarchy.GetByPath({"root"});
    ASSERT_NE(nullptr, root_node);
    EXPECT_EQ("UNHEALTHY",
              root_node->node().get_property<inspect::StringPropertyValue>("status")->value());
    EXPECT_EQ(nullptr, root_node->node().get_property<inspect::StringPropertyValue>("error"));
    EXPECT_NE(nullptr, hierarchy.GetByPath({"root", "conditions", "VSYNC_STALLED"}));
  }

  // A TIMEOUT is informative, so it replaces the record and is encoded as status "ERROR" with
  // the error named separately and a synthetic DISPATCHER_TIMEOUT condition.
  root_driver->driver->SetHealthCheckHandler(
      [](const fdfw::HealthCheckRequest& req)
          -> fit::result<fdfw::HealthCheckError, fdfw::HealthCheckResponse> {
        return fit::error(fdfw::HealthCheckError::kTimeout);
      });
  hc_done = false;
  driver_runner().root_node()->RunHealthCheck(req, [&hc_done](auto result) {
    ASSERT_TRUE(result.is_error());
    hc_done = true;
  });
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(hc_done);
  {
    auto hierarchy = read_hc_inspect();
    const auto* root_node = hierarchy.GetByPath({"root"});
    ASSERT_NE(nullptr, root_node);
    EXPECT_EQ("ERROR",
              root_node->node().get_property<inspect::StringPropertyValue>("status")->value());
    EXPECT_EQ("TIMEOUT",
              root_node->node().get_property<inspect::StringPropertyValue>("error")->value());
    EXPECT_EQ("FAST",
              root_node->node().get_property<inspect::StringPropertyValue>("level")->value());
    EXPECT_NE(nullptr, hierarchy.GetByPath({"root", "conditions", "DISPATCHER_TIMEOUT"}));
    EXPECT_EQ(nullptr, hierarchy.GetByPath({"root", "diagnostics"}));
  }

  StopDriverComponent(std::move(root_driver->controller));
}

TEST_P(DriverRunnerTest, RestartWithPowerDependenciesRootWithoutPowerElementChildWithPowerElement) {
  auto cleanup = fit::defer([this]() { realm().ClearCreateChildHandlers(); });
  SetupDriverRunner();

  EnableIntrospector();

  // Start root driver WITHOUT power element opt-in.
  auto root_driver = StartRootDriver(false);
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  PrepareRealmForSecondDriverComponentStart();
  std::shared_ptr<CreatedChild> child = root_driver->driver->AddChild("second", false, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  bool did_bind_1 = false;
  child->node_controller.value()->WaitForDriver().Then(
      [&did_bind_1](fidl::Result<fuchsia_driver_framework::NodeController::WaitForDriver>& result) {
        if (result.is_ok() && result.value().driver_started_node_token().has_value()) {
          did_bind_1 = true;
          return;
        }
        ZX_ASSERT_MSG(false, " WaitForDriver failed");
      });
  auto [driver, controller] = StartSecondDriver("dev.second", false, false, false, {}, true);
  EXPECT_TRUE(did_bind_1);
  StopListener& stop_listener_second = ServeStopListener(std::move(controller));
  StopListener& stop_listener_root = ServeStopListener(std::move(root_driver->controller));

  zx::eventpair d_ep1, d_ep2;
  ASSERT_EQ(ZX_OK, zx::eventpair::create(0, &d_ep1, &d_ep2));

  zx::event token;
  ASSERT_EQ(zx::event::create(0, &token), ZX_OK);
  std::vector<fuchsia_power_broker::LevelDependency> power_deps;
  power_deps.push_back(fuchsia_power_broker::LevelDependency{{
      .dependent_level = 1,
      .requires_token = std::move(token),
      .requires_level_by_preference = std::vector<uint8_t>{1},
  }});

  zx::event cpu_override_token;
  ASSERT_EQ(zx::event::create(0, &cpu_override_token), ZX_OK);

  zx::eventpair release_fence1, release_fence2;
  ASSERT_EQ(ZX_OK, zx::eventpair::create(0, &release_fence1, &release_fence2));

  realm().AddCreateChildHandler([](const fdecl::CollectionRef& collection, const fdecl::Child& decl,
                                   const std::vector<fdecl::Offer>& offers) {
    if (collection.name() == "boot-drivers" &&
        (decl.name().value() == "root" || decl.name().value() == "dev.second")) {
      return true;
    }
    return false;
  });

  // Restart the subtree rooted at "root" (where root has NO power element, but child "second"
  // DOES).
  driver_runner().RestartWithDictionaryAndPowerDependencies(
      "root", std::move(d_ep1), std::move(power_deps), std::move(cpu_override_token), {},
      std::move(release_fence2));

  while (!stop_listener_second.is_stopped() || !stop_listener_root.is_stopped()) {
    RunLoopUntilIdle();
  }

  // Start root again WITHOUT power element.
  StartDriverHandler root_start_handler = [this](TestDriver* driver,
                                                 fdfw::DriverStartArgs start_args) {
    ValidateProgram(start_args.program(), root_driver_binary, "false", "false", "false");
  };
  auto root_driver_2 = StartDriverWithConfig("root",
                                             {
                                                 .url = root_driver_url,
                                                 .binary = root_driver_binary,
                                                 .use_dynamic_linker = use_dynamic_linker(),
                                                 .suspend_enabled = false,
                                             },
                                             std::move(root_start_handler));

  // Root driver re-adds child "second".
  std::shared_ptr<CreatedChild> child_2 = root_driver_2.driver->AddChild("second", false, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  bool did_bind_2 = false;
  child_2->node_controller.value()->WaitForDriver().Then(
      [&did_bind_2](fidl::Result<fuchsia_driver_framework::NodeController::WaitForDriver>& result) {
        if (result.is_ok() && result.value().driver_started_node_token().has_value()) {
          did_bind_2 = true;
          return;
        }
        ZX_ASSERT_MSG(false, " WaitForDriver failed");
      });

  async::Loop background_loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  background_loop.StartThread("TestTopologyLoop");

  auto svc_endpoints = fidl::Endpoints<fuchsia_io::Directory>::Create();
  auto test_topology = std::make_unique<TestTopology>(background_loop.dispatcher());
  auto svc_dir = std::make_unique<TestDirectory>(background_loop.dispatcher());
  bool did_connect = false;
  svc_dir->SetDirents({"fuchsia.power.broker.Topology"});
  svc_dir->SetOpenHandler([&test_topology, &did_connect](const std::string& path,
                                                         fidl::ServerEnd<fuchsia_io::Node> object) {
    if (path == "fuchsia.power.broker.Topology") {
      test_topology->Bind(fidl::ServerEnd<fuchsia_power_broker::Topology>(object.TakeChannel()));
      did_connect = true;
    }
  });

  libsync::Completion bound_completion;
  async::PostTask(background_loop.dispatcher(), [&]() {
    svc_dir->Bind(std::move(svc_endpoints.server));
    bound_completion.Signal();
  });
  bound_completion.Wait();

  // Start second driver WITH power element opt-in and verify it connects to the topology in /svc
  // and receives the overrides from the non-PE root.
  auto [driver_2, controller_2] =
      StartSecondDriver("dev.second", false, false, false, std::move(svc_endpoints.client), true);
  {
    auto deadline = zx::deadline_after(zx::sec(5));
    while (!did_bind_2 && zx::clock::get_monotonic() < deadline) {
      RunLoopUntilIdle();
      zx::nanosleep(zx::deadline_after(zx::msec(10)));
    }
  }
  EXPECT_TRUE(did_bind_2);
  EXPECT_TRUE(did_connect);
  ServeStopListener(std::move(controller_2));

  libsync::Completion destroy_completion;
  async::PostTask(background_loop.dispatcher(), [&]() {
    svc_dir.reset();
    test_topology.reset();
    destroy_completion.Signal();
  });
  destroy_completion.Wait();
  background_loop.Quit();
  background_loop.JoinThreads();

  StopDriverComponent(std::move(root_driver_2.controller));
}

TEST_P(DriverRunnerTest, AddSpecPrecreatesColocatedDriverHost) {
  if (use_dynamic_linker()) {
    return;
  }
  SetupDriverRunner();
  PrepareRealmForStartDriverHost(/*use_next_vdso=*/true);

  auto [client_end, server_end] = fidl::Endpoints<fdfw::CompositeNodeManager>::Create();
  fidl::BindServer(dispatcher(), std::move(server_end), &driver_runner());
  fidl::WireClient<fdfw::CompositeNodeManager> composite_node_manager(std::move(client_end),
                                                                      dispatcher());

  EXPECT_TRUE(driver_runner().driver_hosts().is_empty());

  fidl::Arena<> arena;
  fdfw::CompositeNodeSpec spec1({
      .name = "test-group-1",
      .parents2 = std::vector<fdfw::ParentSpec2>{fdfw::ParentSpec2({
          .bind_rules = {fdf::MakeAcceptBindRule("test", 1u)},
          .properties = std::vector<fdfw::NodeProperty2>(),
      })},
      .driver_host = "#my-host",
  });

  bool add_spec_1_done = false;
  composite_node_manager->AddSpec(fidl::ToWire(arena, spec1))
      .Then(
          [&add_spec_1_done](fidl::WireUnownedResult<fdfw::CompositeNodeManager::AddSpec>& result) {
            ASSERT_TRUE(result.ok());
            ASSERT_TRUE(result->is_ok());
            add_spec_1_done = true;
          });
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(add_spec_1_done);

  ASSERT_EQ(1u, driver_runner().driver_hosts().size_slow());
  const driver_manager::DriverHostComponent* host1 = &driver_runner().driver_hosts().front();
  EXPECT_EQ("#my-host", host1->name_for_colocation());

  fdfw::CompositeNodeSpec spec2({
      .name = "test-group-2",
      .parents2 = std::vector<fdfw::ParentSpec2>{fdfw::ParentSpec2({
          .bind_rules = {fdf::MakeAcceptBindRule("test", 2u)},
          .properties = std::vector<fdfw::NodeProperty2>(),
      })},
      .driver_host = "#my-host",
  });

  bool add_spec_2_done = false;
  composite_node_manager->AddSpec(fidl::ToWire(arena, spec2))
      .Then(
          [&add_spec_2_done](fidl::WireUnownedResult<fdfw::CompositeNodeManager::AddSpec>& result) {
            ASSERT_TRUE(result.ok());
            ASSERT_TRUE(result->is_ok());
            add_spec_2_done = true;
          });
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(add_spec_2_done);

  ASSERT_EQ(1u, driver_runner().driver_hosts().size_slow());
  EXPECT_EQ(host1, &driver_runner().driver_hosts().front());

  bool shutdown_done = false;
  driver_runner().ShutdownAllDrivers([&shutdown_done]() { shutdown_done = true; });
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(shutdown_done);
  EXPECT_TRUE(driver_runner().driver_hosts().is_empty());
}

namespace {

fidl::Client<fdfw::Node> AddChildWithDevfsClass(async_dispatcher_t* dispatcher,
                                                fidl::Client<fdfw::Node>& parent_node,
                                                std::string child_name,
                                                std::optional<std::string> class_name, bool owned,
                                                std::optional<fdfw::NodeError> expected_error,
                                                bool& completed) {
  fdfw::DevfsAddArgs devfs_args;
  if (class_name.has_value()) {
    devfs_args.class_name(*std::move(class_name));
  }
  fdfw::NodeAddArgs args;
  args.name(std::move(child_name));
  args.devfs_args(std::move(devfs_args));

  auto controller_endpoints = fidl::Endpoints<fdfw::NodeController>::Create();
  auto child_node_endpoints = fidl::Endpoints<fdfw::Node>::Create();
  fidl::ServerEnd<fdfw::Node> child_node_server;
  if (owned) {
    child_node_server = std::move(child_node_endpoints.server);
  }

  completed = false;
  parent_node
      ->AddChild(
          {std::move(args), std::move(controller_endpoints.server), std::move(child_node_server)})
      .Then([expected_error, &completed](fidl::Result<fdfw::Node::AddChild>& result) {
        completed = true;
        if (expected_error.has_value()) {
          ASSERT_TRUE(result.is_error());
          ASSERT_TRUE(result.error_value().is_domain_error())
              << result.error_value().FormatDescription();
          EXPECT_EQ(*expected_error, result.error_value().domain_error());
        } else {
          EXPECT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
        }
      });

  if (owned) {
    return fidl::Client<fdfw::Node>(std::move(child_node_endpoints.client), dispatcher);
  }
  return {};
}

}  // namespace

// Verify transition allowlist enforcement when program.devfs_class_names is omitted.
TEST_P(DriverRunnerTest, DevfsClassNameOmittedUsesTransitionAllowlist) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  bool allowed_done = false;
  auto allowed_node =
      AddChildWithDevfsClass(dispatcher(), root_driver->driver->node(), "allowed_class",
                             "driver_runner_test", /*owned=*/true, std::nullopt, allowed_done);
  bool disallowed_done = false;
  AddChildWithDevfsClass(dispatcher(), root_driver->driver->node(), "disallowed_class",
                         "not_allowed_class_name", /*owned=*/true,
                         fdfw::NodeError::kUnsupportedArgs, disallowed_done);

  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(allowed_done);
  EXPECT_TRUE(disallowed_done);
}

// Verify declared program.devfs_class_names replaces the transition allowlist without fallback.
TEST_P(DriverRunnerTest, DevfsClassNameDeclaredReplacesAllowlist) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  PrepareRealmForSecondDriverComponentStart();
  std::shared_ptr<CreatedChild> child = root_driver->driver->AddChild("second", false, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  const std::vector<std::string> declared = {"foo", "bar"};
  Driver second_driver = {
      .url = second_driver_url,
      .binary = second_driver_binary,
      .colocate = true,
      .use_dynamic_linker = use_dynamic_linker(),
      .devfs_class_names = declared,
  };
  StartDriverHandler start_handler = [this, declared](TestDriver* driver,
                                                      fdfw::DriverStartArgs start_args) {
    ValidateProgram(start_args.program(), second_driver_binary, "true", "false", "false",
                    use_dynamic_linker() ? "true" : "false", declared);
  };
  StartDriverResult start_result =
      StartDriverWithConfig("dev.second", std::move(second_driver), std::move(start_handler),
                            kDefaultSecondDriverPkgConfig);
  ASSERT_NE(start_result.driver, nullptr);

  bool foo_done = false;
  auto foo_node = AddChildWithDevfsClass(dispatcher(), start_result.driver->node(), "foo_child",
                                         "foo", /*owned=*/true, std::nullopt, foo_done);
  bool bar_done = false;
  auto bar_node = AddChildWithDevfsClass(dispatcher(), start_result.driver->node(), "bar_child",
                                         "bar", /*owned=*/true, std::nullopt, bar_done);
  bool undeclared_done = false;
  AddChildWithDevfsClass(dispatcher(), start_result.driver->node(), "undeclared_child", "baz",
                         /*owned=*/true, fdfw::NodeError::kUnsupportedArgs, undeclared_done);
  bool allowlisted_done = false;
  AddChildWithDevfsClass(dispatcher(), start_result.driver->node(), "allowlisted_child",
                         "driver_runner_test", /*owned=*/true, fdfw::NodeError::kUnsupportedArgs,
                         allowlisted_done);

  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(foo_done);
  EXPECT_TRUE(bar_done);
  EXPECT_TRUE(undeclared_done);
  EXPECT_TRUE(allowlisted_done);

  // Verify multi-hop OwnedByParent children inherit and enforce the owning DriverComponent's list.
  bool mid_done = false;
  auto mid_node = AddChildWithDevfsClass(dispatcher(), foo_node, "mid_child", std::nullopt,
                                         /*owned=*/true, std::nullopt, mid_done);
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(mid_done);

  bool grandchild_ok_done = false;
  auto grandchild_ok = AddChildWithDevfsClass(dispatcher(), mid_node, "grandchild_ok", "bar",
                                              /*owned=*/true, std::nullopt, grandchild_ok_done);
  bool grandchild_bad_done = false;
  AddChildWithDevfsClass(dispatcher(), mid_node, "grandchild_bad", "driver_runner_test",
                         /*owned=*/true, fdfw::NodeError::kUnsupportedArgs, grandchild_bad_done);
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(grandchild_ok_done);
  EXPECT_TRUE(grandchild_bad_done);
}

// Verify explicit empty program.devfs_class_names denies even transition-allowlisted class names,
// while still allowing topological-only devfs_args without a class_name.
TEST_P(DriverRunnerTest, DevfsClassNameEmptyListDeniesAllClasses) {
  SetupDriverRunner();

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  PrepareRealmForSecondDriverComponentStart();
  std::shared_ptr<CreatedChild> child = root_driver->driver->AddChild("second", false, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  const std::vector<std::string> empty_list = {};
  Driver second_driver = {
      .url = second_driver_url,
      .binary = second_driver_binary,
      .colocate = true,
      .use_dynamic_linker = use_dynamic_linker(),
      .devfs_class_names = empty_list,
  };
  StartDriverHandler start_handler = [this, empty_list](TestDriver* driver,
                                                        fdfw::DriverStartArgs start_args) {
    ValidateProgram(start_args.program(), second_driver_binary, "true", "false", "false",
                    use_dynamic_linker() ? "true" : "false", empty_list);
  };
  StartDriverResult start_result =
      StartDriverWithConfig("dev.second", std::move(second_driver), std::move(start_handler),
                            kDefaultSecondDriverPkgConfig);
  ASSERT_NE(start_result.driver, nullptr);

  bool allowlisted_done = false;
  AddChildWithDevfsClass(dispatcher(), start_result.driver->node(), "allowlisted_child",
                         "driver_runner_test", /*owned=*/true, fdfw::NodeError::kUnsupportedArgs,
                         allowlisted_done);
  bool topo_only_done = false;
  auto topo_only =
      AddChildWithDevfsClass(dispatcher(), start_result.driver->node(), "topo_only_child",
                             std::nullopt, /*owned=*/true, std::nullopt, topo_only_done);

  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(allowlisted_done);
  EXPECT_TRUE(topo_only_done);
}

// Verify malformed program.devfs_class_names (Str instead of StrVec) fails driver start closed.
TEST_P(DriverRunnerTest, DevfsClassNameMalformedFailsDriverStart) {
  SetupDriverRunner();

  // Start the root driver so DriverRunnerTestBase::TearDown() has an active driver host binding.
  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  PrepareRealmForSecondDriverComponentStart();
  std::shared_ptr<CreatedChild> child = root_driver->driver->AddChild("second", false, false);
  EXPECT_TRUE(RunLoopUntilIdle());
  ASSERT_EQ(1u, driver_runner().root_node()->children().size());
  std::shared_ptr<Node> child_node = driver_runner().root_node()->children().front();

  fidl::Arena arena;
  fidl::VectorView<fuchsia_data::wire::DictionaryEntry> entries(arena, 4);
  entries[0].key.Set(arena, "binary");
  entries[0].value = fuchsia_data::wire::DictionaryValue::WithStr(arena, second_driver_binary);
  entries[1].key.Set(arena, "colocate");
  entries[1].value = fuchsia_data::wire::DictionaryValue::WithStr(arena, "true");
  entries[2].key.Set(arena, "use_dynamic_linker");
  entries[2].value =
      fuchsia_data::wire::DictionaryValue::WithStr(arena, use_dynamic_linker() ? "true" : "false");
  entries[3].key.Set(arena, "devfs_class_names");
  entries[3].value = fuchsia_data::wire::DictionaryValue::WithStr(arena, "driver_runner_test");

  auto program = fuchsia_data::wire::Dictionary::Builder(arena).entries(entries).Build();
  auto start_info = frunner::wire::ComponentStartInfo::Builder(arena)
                        .resolved_url(second_driver_url)
                        .program(program)
                        .Build();
  auto controller_endpoints = fidl::Endpoints<frunner::ComponentController>::Create();

  std::optional<zx_status_t> start_status;
  child_node->StartDriver(
      start_info, std::move(controller_endpoints.server),
      [&start_status](zx::result<> result) { start_status = result.status_value(); });
  RunLoopUntilIdle();

  ASSERT_TRUE(start_status.has_value());
  EXPECT_EQ(ZX_ERR_INVALID_ARGS, *start_status);
}

TEST_P(DriverRunnerTest, DriverDevelopmentGetCompositeNodeSpecsAndRebind) {
  SetupDriverRunner();

  auto [cnm_client_end, cnm_server_end] = fidl::Endpoints<fdfw::CompositeNodeManager>::Create();
  fidl::BindServer(dispatcher(), std::move(cnm_server_end), &driver_runner());
  fidl::WireClient<fdfw::CompositeNodeManager> composite_node_manager(std::move(cnm_client_end),
                                                                      dispatcher());

  fidl::Arena<> arena;
  auto add_spec = [&](std::string spec_name, uint32_t prop_val) {
    fdfw::CompositeNodeSpec spec({
        .name = spec_name,
        .parents2 = {{
            fdfw::ParentSpec2({
                .bind_rules = {fdf::MakeAcceptBindRule("spec_prop", prop_val)},
                .properties = {fdf::MakeProperty2("spec_prop", prop_val)},
            }),
        }},
    });
    bool done = false;
    composite_node_manager->AddSpec(fidl::ToWire(arena, spec))
        .Then([&done](fidl::WireUnownedResult<fdfw::CompositeNodeManager::AddSpec>& result) {
          ASSERT_TRUE(result.ok());
          ASSERT_TRUE(result->is_ok());
          done = true;
        });
    EXPECT_TRUE(RunLoopUntilIdle());
    EXPECT_TRUE(done);
  };

  // "test-group" matches in CreateDriverIndex(); "unmatched-group" does not.
  add_spec("test-group", 1u);
  add_spec("unmatched-group", 2u);

  driver_manager::DriverDevelopmentService service(driver_runner(), dispatcher());
  auto [dev_client_end, dev_server_end] =
      fidl::Endpoints<fuchsia_driver_development::Manager>::Create();
  fidl::ServerBinding<fuchsia_driver_development::Manager> binding(
      dispatcher(), std::move(dev_server_end), &service, fidl::kIgnoreBindingClosure);
  fidl::WireClient<fuchsia_driver_development::Manager> dev_client(std::move(dev_client_end),
                                                                   dispatcher());

  auto fetch_specs = [&](std::string_view filter) {
    auto [iter_client_end, iter_server_end] =
        fidl::Endpoints<fuchsia_driver_development::CompositeNodeSpecIterator>::Create();
    EXPECT_TRUE(dev_client
                    ->GetCompositeNodeSpecs(fidl::StringView::FromExternal(filter),
                                            std::move(iter_server_end))
                    .ok());
    fidl::WireClient<fuchsia_driver_development::CompositeNodeSpecIterator> iter(
        std::move(iter_client_end), dispatcher());
    std::vector<fuchsia_driver_framework::CompositeInfo> specs;
    bool done = false;
    while (!done) {
      bool batch_done = false;
      iter->GetNext().ThenExactlyOnce(
          [&](fidl::WireUnownedResult<
              fuchsia_driver_development::CompositeNodeSpecIterator::GetNext>& result) {
            if (!result.ok()) {
              done = true;
              batch_done = true;
              return;
            }
            if (result->specs.empty()) {
              done = true;
            } else {
              for (const auto& s : result->specs) {
                specs.push_back(fidl::ToNatural(s));
              }
            }
            batch_done = true;
          });
      EXPECT_TRUE(RunLoopUntilIdle());
      EXPECT_TRUE(batch_done);
    }
    return specs;
  };

  auto all_specs = fetch_specs("");
  ASSERT_EQ(2u, all_specs.size());

  auto filtered = fetch_specs("test-group");
  ASSERT_EQ(1u, filtered.size());
  ASSERT_TRUE(filtered[0].spec().has_value());
  EXPECT_EQ("test-group", filtered[0].spec()->name());
  ASSERT_TRUE(filtered[0].matched_driver().has_value());

  auto missing = fetch_specs("does-not-exist");
  EXPECT_TRUE(missing.empty());

  // Make composite-driver.cm match "unmatched-group" as well, then rebind composites with that URL.
  driver_index().set_match_composite_spec_callback(
      [](fidl::AnyArena& cb_arena, fuchsia_driver_index::wire::MatchCompositeNodeSpecArgs args)
          -> zx::result<fdfw::wire::CompositeDriverMatch> {
        auto driver_info = fdfw::wire::DriverInfo::Builder(cb_arena)
                               .url(cb_arena, "fuchsia-boot:///#meta/composite-driver.cm")
                               .colocate(true)
                               .package_type(fdfw::DriverPackageType::kBoot)
                               .Build();
        auto composite_driver = fdfw::wire::CompositeDriverInfo::Builder(cb_arena)
                                    .composite_name(cb_arena, "test-composite")
                                    .driver_info(driver_info)
                                    .Build();
        auto parent_names = fidl::VectorView<fidl::StringView>(cb_arena, 1);
        parent_names[0] = fidl::StringView(cb_arena, "node-0");
        return zx::ok(fdfw::wire::CompositeDriverMatch::Builder(cb_arena)
                          .composite_driver(composite_driver)
                          .parent_names(parent_names)
                          .primary_parent_index(0)
                          .Build());
      });

  bool rebind_done = false;
  dev_client->RebindCompositesWithDriver("fuchsia-boot:///#meta/composite-driver.cm")
      .Then(
          [&rebind_done](fidl::WireUnownedResult<
                         fuchsia_driver_development::Manager::RebindCompositesWithDriver>& result) {
            ASSERT_TRUE(result.ok());
            ASSERT_TRUE(result->is_ok());
            EXPECT_EQ(2u, result->value()->count);
            rebind_done = true;
          });
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(rebind_done);

  auto rematched = fetch_specs("unmatched-group");
  ASSERT_EQ(1u, rematched.size());
  EXPECT_TRUE(rematched[0].matched_driver().has_value());

  // Disable matching via driver_index returning NOT_FOUND, then rebind composites with that URL:
  // both specs rematch to std::nullopt (unmatched).
  driver_index().set_match_composite_spec_callback(
      [](fidl::AnyArena& cb_arena, fuchsia_driver_index::wire::MatchCompositeNodeSpecArgs args)
          -> zx::result<fdfw::wire::CompositeDriverMatch> { return zx::error(ZX_ERR_NOT_FOUND); });
  rebind_done = false;
  dev_client->RebindCompositesWithDriver("fuchsia-boot:///#meta/composite-driver.cm")
      .Then(
          [&rebind_done](fidl::WireUnownedResult<
                         fuchsia_driver_development::Manager::RebindCompositesWithDriver>& result) {
            ASSERT_TRUE(result.ok());
            ASSERT_TRUE(result->is_ok());
            EXPECT_EQ(2u, result->value()->count);
            rebind_done = true;
          });
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(rebind_done);

  auto disabled_specs = fetch_specs("");
  ASSERT_EQ(2u, disabled_specs.size());
  for (const auto& s : disabled_specs) {
    EXPECT_FALSE(s.matched_driver().has_value());
  }
}

TEST_P(DriverRunnerTest, DriverDevelopmentGetCompositeNodeSpecsPaginationAndAddSpecValidation) {
  SetupDriverRunner();

  auto [cnm_client_end, cnm_server_end] = fidl::Endpoints<fdfw::CompositeNodeManager>::Create();
  fidl::BindServer(dispatcher(), std::move(cnm_server_end), &driver_runner());
  fidl::WireClient<fdfw::CompositeNodeManager> composite_node_manager(std::move(cnm_client_end),
                                                                      dispatcher());

  fidl::Arena<> arena;
  auto expect_add_spec_err = [&](fdfw::CompositeNodeSpec spec,
                                 fdfw::CompositeNodeSpecError expected) {
    bool done = false;
    composite_node_manager->AddSpec(fidl::ToWire(arena, spec))
        .Then([&done, expected](fidl::WireUnownedResult<fdfw::CompositeNodeManager::AddSpec>& res) {
          ASSERT_TRUE(res.ok());
          ASSERT_TRUE(res->is_error());
          EXPECT_EQ(expected, res->error_value());
          done = true;
        });
    EXPECT_TRUE(RunLoopUntilIdle());
    EXPECT_TRUE(done);
  };

  expect_add_spec_err(fdfw::CompositeNodeSpec({
                          .name = "",
                          .parents2 = {{fdfw::ParentSpec2({
                              .bind_rules = {fdf::MakeAcceptBindRule("k", 1u)},
                              .properties = {},
                          })}},
                      }),
                      fdfw::CompositeNodeSpecError::kMissingArgs);

  expect_add_spec_err(fdfw::CompositeNodeSpec({
                          .name = "empty-rules",
                          .parents2 = {{fdfw::ParentSpec2({.bind_rules = {}, .properties = {}})}},
                      }),
                      fdfw::CompositeNodeSpecError::kDriverIndexFailure);

  expect_add_spec_err(fdfw::CompositeNodeSpec({
                          .name = "unknown-cond",
                          .parents2 = {{fdfw::ParentSpec2({
                              .bind_rules = {fdfw::BindRule2{{
                                  .key = "k",
                                  .condition = fdfw::Condition::kUnknown,
                                  .values = {fdfw::NodePropertyValue::WithIntValue(1u)},
                              }}},
                              .properties = {},
                          })}},
                      }),
                      fdfw::CompositeNodeSpecError::kDriverIndexFailure);

  // Add > 7 specs (page size is 7) and verify CompositeNodeSpecIterator paginates all of them.
  constexpr size_t kNumSpecs = 10;
  for (size_t i = 0; i < kNumSpecs; ++i) {
    fdfw::CompositeNodeSpec spec({
        .name = "spec-" + std::to_string(i),
        .parents2 = {{fdfw::ParentSpec2({
            .bind_rules = {fdf::MakeAcceptBindRule("spec_prop", static_cast<uint32_t>(i))},
            .properties = {fdf::MakeProperty2("spec_prop", static_cast<uint32_t>(i))},
        })}},
    });
    bool done = false;
    composite_node_manager->AddSpec(fidl::ToWire(arena, spec))
        .Then([&done](fidl::WireUnownedResult<fdfw::CompositeNodeManager::AddSpec>& result) {
          ASSERT_TRUE(result.ok());
          ASSERT_TRUE(result->is_ok());
          done = true;
        });
    EXPECT_TRUE(RunLoopUntilIdle());
    EXPECT_TRUE(done);
  }

  driver_manager::DriverDevelopmentService service(driver_runner(), dispatcher());
  auto [dev_client_end, dev_server_end] =
      fidl::Endpoints<fuchsia_driver_development::Manager>::Create();
  fidl::ServerBinding<fuchsia_driver_development::Manager> binding(
      dispatcher(), std::move(dev_server_end), &service, fidl::kIgnoreBindingClosure);
  fidl::WireClient<fuchsia_driver_development::Manager> dev_client(std::move(dev_client_end),
                                                                   dispatcher());

  auto [iter_client_end, iter_server_end] =
      fidl::Endpoints<fuchsia_driver_development::CompositeNodeSpecIterator>::Create();
  ASSERT_TRUE(
      dev_client
          ->GetCompositeNodeSpecs(fidl::StringView::FromExternal(""), std::move(iter_server_end))
          .ok());
  fidl::WireClient<fuchsia_driver_development::CompositeNodeSpecIterator> iter(
      std::move(iter_client_end), dispatcher());

  std::vector<size_t> batch_sizes;
  std::unordered_set<std::string> seen_names;
  bool done = false;
  while (!done) {
    bool batch_done = false;
    iter->GetNext().ThenExactlyOnce(
        [&](fidl::WireUnownedResult<fuchsia_driver_development::CompositeNodeSpecIterator::GetNext>&
                result) {
          ASSERT_TRUE(result.ok());
          batch_sizes.push_back(result->specs.size());
          if (result->specs.empty()) {
            done = true;
          } else {
            for (const auto& s : result->specs) {
              ASSERT_TRUE(s.has_spec() && s.spec().has_name());
              seen_names.emplace(s.spec().name().get());
            }
          }
          batch_done = true;
        });
    EXPECT_TRUE(RunLoopUntilIdle());
    EXPECT_TRUE(batch_done);
  }

  EXPECT_EQ((std::vector<size_t>{7, 3, 0}), batch_sizes);
  EXPECT_EQ(kNumSpecs, seen_names.size());
}

TEST_P(DriverRunnerTest, CompositeMatchSkipsMatchDriverAndPrioritizesOverStandalone) {
  std::vector<std::string> match_driver_node_names;
  FakeDriverIndex driver_index(
      dispatcher(),
      [&match_driver_node_names](auto args) -> zx::result<FakeDriverIndex::MatchResult> {
        match_driver_node_names.emplace_back(args.name().get());
        if (args.name().get() == "comp-parent") {
          return zx::ok(FakeDriverIndex::MatchResult{
              .url = second_driver_url,
          });
        }
        return zx::error(ZX_ERR_NOT_FOUND);
      });
  driver_index.set_match_composite_spec_callback(
      [](fidl::AnyArena& arena, fuchsia_driver_index::wire::MatchCompositeNodeSpecArgs args)
          -> zx::result<fdfw::wire::CompositeDriverMatch> {
        if (args.has_name() && args.name().get() == "priority-spec") {
          auto driver_info = fdfw::wire::DriverInfo::Builder(arena)
                                 .url(arena, "fuchsia-boot:///#meta/composite-driver.cm")
                                 .colocate(true)
                                 .package_type(fdfw::DriverPackageType::kBoot)
                                 .Build();
          auto composite_driver = fdfw::wire::CompositeDriverInfo::Builder(arena)
                                      .composite_name(arena, "priority-composite")
                                      .driver_info(driver_info)
                                      .Build();
          auto parent_names = fidl::VectorView<fidl::StringView>(arena, 2);
          parent_names[0] = fidl::StringView(arena, "p0");
          parent_names[1] = fidl::StringView(arena, "p1");
          return zx::ok(fdfw::wire::CompositeDriverMatch::Builder(arena)
                            .composite_driver(composite_driver)
                            .parent_names(parent_names)
                            .primary_parent_index(0)
                            .Build());
        }
        return zx::error(ZX_ERR_NOT_FOUND);
      });
  SetupDriverRunner(std::move(driver_index));

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  auto [cnm_client_end, cnm_server_end] = fidl::Endpoints<fdfw::CompositeNodeManager>::Create();
  fidl::BindServer(dispatcher(), std::move(cnm_server_end), &driver_runner());
  fidl::WireClient<fdfw::CompositeNodeManager> composite_node_manager(std::move(cnm_client_end),
                                                                      dispatcher());

  fidl::Arena<> arena;
  fdfw::CompositeNodeSpec fidl_spec({
      .name = "priority-spec",
      .parents2 = {{
          fdfw::ParentSpec2({
              .bind_rules = {fdf::MakeAcceptBindRule("parent_key", 1u)},
              .properties = {fdf::MakeProperty2("parent_key", 1u)},
          }),
          fdfw::ParentSpec2({
              .bind_rules = {fdf::MakeAcceptBindRule("parent_key", 2u)},
              .properties = {fdf::MakeProperty2("parent_key", 2u)},
          }),
      }},
  });
  bool add_done = false;
  composite_node_manager->AddSpec(fidl::ToWire(arena, fidl_spec))
      .Then([&add_done](fidl::WireUnownedResult<fdfw::CompositeNodeManager::AddSpec>& res) {
        ASSERT_TRUE(res.ok());
        ASSERT_TRUE(res->is_ok());
        add_done = true;
      });
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(add_done);

  std::shared_ptr<CreatedChild> child =
      root_driver->driver->AddChild(fdfw::NodeAddArgs({
                                        .name = "comp-parent",
                                        .properties2 = {{fdf::MakeProperty2("parent_key", 1u)}},
                                    }),
                                    false, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  // "comp-parent" matched "priority-spec" locally, so MatchDriver must not be called for it,
  // and parent 0 must be bound.
  EXPECT_EQ(
      std::find(match_driver_node_names.begin(), match_driver_node_names.end(), "comp-parent"),
      match_driver_node_names.end());
  ASSERT_TRUE(driver_runner()
                  .composite_node_spec_manager()
                  .specs()
                  .at("priority-spec")
                  ->GetParentResources()
                  .at(0));

  StopDriverComponent(std::move(root_driver->controller));
}

TEST_P(DriverRunnerTest, MatchUnmatchedSpecsSkipsMidRemoveRebindingComposite) {
  size_t match_composite_calls = 0;
  std::vector<std::optional<std::string>> seen_driver_url_suffixes;
  FakeDriverIndex fake_driver_index(dispatcher(),
                                    [](auto args) -> zx::result<FakeDriverIndex::MatchResult> {
                                      return zx::error(ZX_ERR_NOT_FOUND);
                                    });
  fake_driver_index.set_match_composite_spec_callback(
      [&match_composite_calls, &seen_driver_url_suffixes](
          fidl::AnyArena& arena, fuchsia_driver_index::wire::MatchCompositeNodeSpecArgs args)
          -> zx::result<fdfw::wire::CompositeDriverMatch> {
        if (!args.has_name() || args.name().get() != "rebind-spec") {
          return zx::error(ZX_ERR_NOT_FOUND);
        }
        ++match_composite_calls;
        if (args.has_driver_url_suffix()) {
          seen_driver_url_suffixes.emplace_back(std::string(args.driver_url_suffix().get()));
        } else {
          seen_driver_url_suffixes.emplace_back(std::nullopt);
        }
        const std::string_view url =
            (args.has_driver_url_suffix() && args.driver_url_suffix().get() == "second-driver.cm")
                ? std::string_view(second_driver_url)
                : std::string_view("fuchsia-boot:///#meta/composite-driver.cm");
        auto driver_info = fdfw::wire::DriverInfo::Builder(arena)
                               .url(arena, url)
                               .colocate(true)
                               .package_type(fdfw::DriverPackageType::kBoot)
                               .Build();
        auto composite_driver = fdfw::wire::CompositeDriverInfo::Builder(arena)
                                    .composite_name(arena, "rebind-composite")
                                    .driver_info(driver_info)
                                    .Build();
        auto parent_names = fidl::VectorView<fidl::StringView>(arena, 2);
        parent_names[0] = fidl::StringView(arena, "p0");
        parent_names[1] = fidl::StringView(arena, "p1");
        return zx::ok(fdfw::wire::CompositeDriverMatch::Builder(arena)
                          .composite_driver(composite_driver)
                          .parent_names(parent_names)
                          .primary_parent_index(0)
                          .Build());
      });
  SetupDriverRunner(std::move(fake_driver_index));

  auto root_driver = StartRootDriver();
  ASSERT_EQ(ZX_OK, root_driver.status_value());

  auto [cnm_client_end, cnm_server_end] = fidl::Endpoints<fdfw::CompositeNodeManager>::Create();
  fidl::BindServer(dispatcher(), std::move(cnm_server_end), &driver_runner());
  fidl::WireClient<fdfw::CompositeNodeManager> composite_node_manager(std::move(cnm_client_end),
                                                                      dispatcher());

  fidl::Arena<> arena;
  fdfw::CompositeNodeSpec fidl_spec({
      .name = "rebind-spec",
      .parents2 = {{
          fdfw::ParentSpec2({
              .bind_rules = {fdf::MakeAcceptBindRule("parent_key", 1u)},
              .properties = {fdf::MakeProperty2("parent_key", 1u)},
          }),
          fdfw::ParentSpec2({
              .bind_rules = {fdf::MakeAcceptBindRule("parent_key", 2u)},
              .properties = {fdf::MakeProperty2("parent_key", 2u)},
          }),
      }},
  });
  bool add_done = false;
  composite_node_manager->AddSpec(fidl::ToWire(arena, fidl_spec))
      .Then([&add_done](fidl::WireUnownedResult<fdfw::CompositeNodeManager::AddSpec>& res) {
        ASSERT_TRUE(res.ok());
        ASSERT_TRUE(res->is_ok());
        add_done = true;
      });
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(add_done);

  PrepareRealmForDriverComponentStart("dev.parent-0.rebind-spec",
                                      "fuchsia-boot:///#meta/composite-driver.cm");
  std::shared_ptr<CreatedChild> p0 =
      root_driver->driver->AddChild(fdfw::NodeAddArgs({
                                        .name = "parent-0",
                                        .properties2 = {{fdf::MakeProperty2("parent_key", 1u)}},
                                    }),
                                    false, false);
  std::shared_ptr<CreatedChild> p1 =
      root_driver->driver->AddChild(fdfw::NodeAddArgs({
                                        .name = "parent-1",
                                        .properties2 = {{fdf::MakeProperty2("parent_key", 2u)}},
                                    }),
                                    false, false);
  EXPECT_TRUE(RunLoopUntilIdle());

  auto [composite_driver, composite_controller] = StartDriverWithConfig(
      "dev.parent-0.rebind-spec",
      {
          .url = "fuchsia-boot:///#meta/composite-driver.cm",
          .binary = std::string(kDefaultCompositeDriverPkgConfig.main_module.open_path),
          .colocate = true,
          .use_dynamic_linker = use_dynamic_linker(),
      },
      std::nullopt, kDefaultCompositeDriverPkgConfig);
  composite_driver->SetDontCloseBindingInStop();
  StopListener& composite_stop_listener = ServeStopListener(std::move(composite_controller));

  // Start rebinding with restart_driver_url_suffix; Stop() stays open so Remove stays in flight.
  std::optional<zx::result<>> rebind_result;
  driver_runner().RebindComposite(
      "rebind-spec", "second-driver.cm",
      [&rebind_result](zx::result<> result) { rebind_result = result; });
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_FALSE(rebind_result.has_value());
  EXPECT_FALSE(composite_stop_listener.is_stopped());
  EXPECT_EQ(2u, match_composite_calls);
  EXPECT_FALSE(driver_runner()
                   .composite_node_spec_manager()
                   .specs()
                   .at("rebind-spec")
                   ->matched_driver()
                   .has_value());

  // NewDriverAvailable triggers TryBindAllAvailable -> MatchUnmatchedSpecs; the mid-Remove
  // rebinding spec must be skipped so its pending driver_url_suffix match is not overwritten.
  driver_index().InvokeWatchDriverResponse();
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_EQ(2u, match_composite_calls);
  EXPECT_FALSE(rebind_result.has_value());
  EXPECT_FALSE(driver_runner()
                   .composite_node_spec_manager()
                   .specs()
                   .at("rebind-spec")
                   ->matched_driver()
                   .has_value());

  // Complete composite Stop() and verify the spec rebinds to second_driver_url cleanly.
  PrepareRealmForDriverComponentStart("dev.parent-0.rebind-spec", second_driver_url);
  composite_driver->CloseBinding();
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(composite_stop_listener.is_stopped());
  ASSERT_TRUE(rebind_result.has_value());
  EXPECT_TRUE(rebind_result->is_ok());

  auto [rebound_driver, rebound_controller] = StartDriverWithConfig(
      "dev.parent-0.rebind-spec",
      {
          .url = second_driver_url,
          .binary = std::string(kDefaultSecondDriverPkgConfig.main_module.open_path),
          .colocate = true,
          .use_dynamic_linker = use_dynamic_linker(),
      },
      std::nullopt, kDefaultSecondDriverPkgConfig);
  ServeStopListener(std::move(rebound_controller));

  EXPECT_EQ(
      second_driver_url,
      driver_runner().composite_node_spec_manager().specs().at("rebind-spec")->MatchedDriverUrl());
  EXPECT_EQ((std::vector<std::optional<std::string>>{std::nullopt, "second-driver.cm"}),
            seen_driver_url_suffixes);

  StopDriverComponent(std::move(root_driver->controller));
}

namespace {

class FakeComponentOwner : public driver_manager::ComponentOwner {
 public:
  void SetController(fidl::ClientEnd<fuchsia_component::Controller> component_controller) override {
  }
  void OnComponentStarted(const std::weak_ptr<driver_manager::BootupTracker>& bootup_tracker,
                          const std::string& moniker,
                          zx::result<driver_manager::StartedComponent> component) override {
    started_results.push_back(component.status_value());
  }
  void RequestStartComponent(
      fuchsia_process::wire::HandleInfo startup_handle, const std::string& moniker,
      const std::weak_ptr<driver_manager::BootupTracker>& bootup_tracker) override {
    start_requests++;
  }
  bool HasComponentController() const override { return has_component_controller; }

  bool has_component_controller = true;
  std::vector<zx_status_t> started_results;
  size_t start_requests = 0;
};

}  // namespace

// Distinct owners that produce the same moniker must not be able to take over each other's
// component while the original owner still has its component.
TEST_P(DriverRunnerTest, RunnerRefusesMonikerOwnedByAnotherOwner) {
  driver_manager::Runner runner(dispatcher(), fidl::WireClient(ConnectToRealm(), dispatcher()),
                                fidl::WireClient(ConnectToIntrospector(), dispatcher()),
                                driver_manager::OfferInjector({}));
  size_t create_child_count = 0;
  realm().SetCreateChildHandler(
      [&create_child_count](fdecl::CollectionRef collection, fdecl::Child decl,
                            std::vector<fdecl::Offer> offers) { create_child_count++; });

  constexpr std::string_view kMoniker = "dev.attacker.foo_bar";
  auto victim = std::make_shared<FakeComponentOwner>();
  auto attacker = std::make_shared<FakeComponentOwner>();

  auto [victim_client, victim_server] = fidl::Endpoints<fuchsia_component::Controller>::Create();
  runner.CreateDriverComponent(victim, std::move(victim_server), kMoniker, second_driver_url,
                               "boot-drivers", {});
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_EQ(1u, create_child_count);
  EXPECT_EQ(1u, victim->start_requests);

  // The attacker's request for the same moniker is refused, and the victim keeps receiving its
  // own component starts.
  auto [attacker_client, attacker_server] =
      fidl::Endpoints<fuchsia_component::Controller>::Create();
  runner.CreateDriverComponent(attacker, std::move(attacker_server), kMoniker, second_driver_url,
                               "boot-drivers", {});
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_EQ(1u, create_child_count);
  EXPECT_THAT(attacker->started_results, ElementsAre(ZX_ERR_ALREADY_EXISTS));
  EXPECT_EQ(0u, attacker->start_requests);

  runner.StartDriverComponent(std::string(kMoniker));
  EXPECT_EQ(2u, victim->start_requests);
  EXPECT_EQ(0u, attacker->start_requests);
  EXPECT_TRUE(victim->started_results.empty());

  // Once the victim no longer has a component, the moniker can be reused.
  victim->has_component_controller = false;
  auto [attacker_client2, attacker_server2] =
      fidl::Endpoints<fuchsia_component::Controller>::Create();
  runner.CreateDriverComponent(attacker, std::move(attacker_server2), kMoniker, second_driver_url,
                               "boot-drivers", {});
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_EQ(2u, create_child_count);
  EXPECT_EQ(1u, attacker->start_requests);
  EXPECT_EQ(2u, victim->start_requests);
}

// The tests are parameterized on whether to use the dynamic linker or not.
INSTANTIATE_TEST_SUITE_P(/* no prefix */, DriverRunnerTest, testing::Values(true, false),
                         [](const testing::TestParamInfo<bool>& info) {
                           if (info.param) {
                             return "DynamicLinker";
                           }
                           return "Legacy";
                         });

}  // namespace driver_runner
