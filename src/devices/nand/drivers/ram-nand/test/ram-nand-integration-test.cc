// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.component.test/cpp/fidl.h>
#include <fidl/fuchsia.driver.development/cpp/fidl.h>
#include <fidl/fuchsia.driver.test/cpp/fidl.h>
#include <fidl/fuchsia.hardware.nand/cpp/wire.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/driver_test_realm/realm_builder/cpp/builder.h>
#include <lib/sys/component/cpp/testing/realm_builder.h>

#include <format>
#include <memory>
#include <string>
#include <string_view>
#include <utility>
#include <vector>

#include <gtest/gtest.h>
#include <ramdevice-client/ramnand.h>

#include "src/lib/testing/predicates/status.h"

namespace {

fuchsia_hardware_nand::wire::RamNandInfo BuildConfig() {
  return {
      .nand_info = {.page_size = 4096,
                    .pages_per_block = 4,
                    .num_blocks = 5,
                    .ecc_bits = 6,
                    .oob_size = 0,
                    .nand_class = fuchsia_hardware_nand::wire::Class::kTest,
                    .partition_guid{}},
  };
}

}  // namespace

namespace ram_nand::testing {

class RamNandIntegrationTest : public ::testing::Test {
 protected:
  void SetUp() override {
    loop_ = std::make_unique<async::Loop>(&kAsyncLoopConfigNoAttachToCurrentThread);
    ASSERT_OK(loop_->StartThread());

    std::vector<fuchsia_component_test::Capability> exposes = {
        fuchsia_component_test::Capability::WithService(
            fuchsia_component_test::Service{{.name = "fuchsia.hardware.nand.RamNandCtlService"}}),
    };

    auto realm_builder = component_testing::RealmBuilder::Create();
    driver_test_realm::Setup(realm_builder, loop_->dispatcher(),
                             driver_test_realm::OptionsBuilder().driver_exposes(exposes).Build(),
                             fuchsia_driver_test::RealmArgs{{
                                 .root_driver = "fuchsia-boot:///platform-bus#meta/platform-bus.cm",
                                 .software_devices =
                                     std::vector{
                                         fuchsia_driver_test::SoftwareDevice{{
                                             .device_name = "ram-nand",
                                         }},
                                     },
                             }});

    realm_ =
        std::make_unique<component_testing::RealmRoot>(realm_builder.Build(loop_->dispatcher()));
    ASSERT_OK(driver_test_realm::WaitForBootup(*realm_));
  }

  void TearDown() override {
    if (realm_) {
      driver_test_realm::ShutdownRealm(*realm_);
      realm_.reset();
    }
    if (loop_) {
      loop_->Shutdown();
      loop_.reset();
    }
  }

  fidl::UnownedClientEnd<fuchsia_io::Directory> ExposedDir() const {
    return fidl::UnownedClientEnd<fuchsia_io::Directory>(
        realm_->component().exposed().unowned_channel());
  }

  zx::result<ramdevice_client::RamNand> CreateRamNand(
      fuchsia_hardware_nand::wire::RamNandInfo config = BuildConfig()) const {
    return ramdevice_client::RamNand::Create(ExposedDir(), std::move(config));
  }

  zx::result<bool> HasNode(std::string_view moniker) const {
    zx::result manager = component::ConnectAt<fuchsia_driver_development::Manager>(ExposedDir());
    if (manager.is_error()) {
      return manager.take_error();
    }
    auto [info_client, info_server] =
        fidl::Endpoints<fuchsia_driver_development::NodeInfoIterator>::Create();
    fit::result result = fidl::Call(*manager)->GetNodeInfo({{
        .node_filter = {std::string(moniker)},
        .iterator = std::move(info_server),
        .exact_match = true,
    }});
    if (result.is_error()) {
      return zx::error(result.error_value().status());
    }
    fidl::Result info_next = fidl::Call(info_client)->GetNext();
    if (info_next.is_error()) {
      return zx::error(info_next.error_value().status());
    }
    return zx::ok(!info_next->nodes().empty());
  }

 private:
  std::unique_ptr<async::Loop> loop_;
  std::unique_ptr<component_testing::RealmRoot> realm_;
};

TEST_F(RamNandIntegrationTest, TrivialLifetime) {
  std::string moniker;
  {
    zx::result result = CreateRamNand();
    ASSERT_OK(result.status_value());
    moniker = std::format("ram-nand.nand-ctl.{}", result->name());
    zx::result has_node = HasNode(moniker);
    ASSERT_OK(has_node);
    ASSERT_TRUE(has_node.value());
  }

  zx::result has_node = HasNode(moniker);
  ASSERT_OK(has_node);
  EXPECT_FALSE(has_node.value()) << "Device node still exists after destruction: " << moniker;
}

TEST_F(RamNandIntegrationTest, MoveAssignmentUnlinksPrevious) {
  std::string first_moniker;
  std::string second_moniker;
  {
    zx::result first = CreateRamNand();
    ASSERT_OK(first.status_value());
    first_moniker = std::format("ram-nand.nand-ctl.{}", first->name());

    zx::result second = CreateRamNand();
    ASSERT_OK(second.status_value());
    second_moniker = std::format("ram-nand.nand-ctl.{}", second->name());

    first.value() = std::move(second.value());

    zx::result has_first = HasNode(first_moniker);
    ASSERT_OK(has_first);
    EXPECT_FALSE(has_first.value())
        << "Previous device node still exists after move assignment: " << first_moniker;

    zx::result has_second = HasNode(second_moniker);
    ASSERT_OK(has_second);
    EXPECT_TRUE(has_second.value());
  }

  zx::result has_second = HasNode(second_moniker);
  ASSERT_OK(has_second);
  EXPECT_FALSE(has_second.value())
      << "Device node still exists after destruction: " << second_moniker;
}

TEST_F(RamNandIntegrationTest, ExportConfig) {
  fuchsia_hardware_nand::wire::RamNandInfo config = BuildConfig();
  config.export_nand_config = true;

  zx::result device = CreateRamNand(std::move(config));
  ASSERT_OK(device.status_value());
}

TEST_F(RamNandIntegrationTest, ExportPartitions) {
  fuchsia_hardware_nand::wire::RamNandInfo config = BuildConfig();
  config.export_partition_map = true;

  zx::result device = CreateRamNand(std::move(config));
  ASSERT_OK(device.status_value());
}

TEST_F(RamNandIntegrationTest, CreateFailure) {
  fuchsia_hardware_nand::wire::RamNandInfo config = BuildConfig();
  config.nand_info.num_blocks = 0;

  zx::result device = CreateRamNand(std::move(config));
  ASSERT_STATUS(device.status_value(), ZX_ERR_INVALID_ARGS);
}

}  // namespace ram_nand::testing
