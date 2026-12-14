// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.hardware.adb/cpp/fidl.h>
#include <fidl/fuchsia.io/cpp/wire.h>
#include <fidl/fuchsia.storage.block/cpp/wire.h>
#include <fuchsia/hardware/power/statecontrol/cpp/fidl.h>
#include <fuchsia/hardware/power/statecontrol/cpp/fidl_test_base.h>
#include <lib/android_bootloader_message/android_bootloader_message.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/fidl/cpp/binding_set.h>
#include <lib/sys/component/cpp/testing/realm_builder.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/vfs/cpp/pseudo_dir.h>
#include <lib/vfs/cpp/remote_dir.h>
#include <lib/vfs/cpp/service.h>

#include <algorithm>
#include <atomic>
#include <cstdint>
#include <memory>
#include <optional>
#include <string>
#include <vector>

#include <gtest/gtest.h>

#include "src/lib/testing/loop_fixture/real_loop_fixture.h"
#include "src/storage/lib/block_server/fake_server.h"

namespace adb_reboot {

enum class MiscBehavior {
  kNormal,
  kStall,
  kClose,
};

class FakeBlockDeviceComponent : public component_testing::LocalComponentImpl {
 public:
  explicit FakeBlockDeviceComponent(uint32_t block_size = 512,
                                    MiscBehavior behavior = MiscBehavior::kNormal)
      : vmo_size_(std::max<size_t>(8192, static_cast<size_t>(block_size) * 2)),
        behavior_(behavior) {
    if (behavior_ != MiscBehavior::kNormal) {
      return;
    }
    zx::vmo vmo;
    zx_status_t status = zx::vmo::create(vmo_size_, 0, &vmo);
    ZX_ASSERT(status == ZX_OK);
    status = vmo.duplicate(ZX_RIGHT_SAME_RIGHTS, &vmo_);
    ZX_ASSERT(status == ZX_OK);
    block_server::PartitionInfo info = {};
    info.block_count = vmo_size_ / block_size;
    info.block_size = block_size;
    info.type_guid[0] = 1;
    info.instance_guid[0] = 2;
    info.name = "misc";
    server_ = std::make_unique<block_server::FakeServer>(info, std::move(vmo));
  }

  void OnStart() override {
    if (behavior_ == MiscBehavior::kStall) {
      auto [client, server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
      stalled_dir_ = std::move(server);
      ZX_ASSERT(outgoing()->root_dir()->AddEntry(
                    "misc", std::make_unique<vfs::RemoteDir>(std::move(client))) == ZX_OK);
      return;
    }
    outgoing()->GetOrCreateDirectory("misc")->AddEntry(
        fidl::DiscoverableProtocolName<fuchsia_storage_block::Block>,
        std::make_unique<vfs::Service>(
            [this](fidl::ServerEnd<fuchsia_storage_block::Block> request) {
              if (behavior_ == MiscBehavior::kClose) {
                return;
              }
              server_->Serve(std::move(request));
            }));
  }

  void ReadVmo(void* buffer, uint64_t offset, size_t size) {
    zx_status_t status = vmo_.read(buffer, offset, size);
    ZX_ASSERT(status == ZX_OK);
  }

  void WriteVmo(const void* buffer, uint64_t offset, size_t size) {
    zx_status_t status = vmo_.write(buffer, offset, size);
    ZX_ASSERT(status == ZX_OK);
  }

  size_t vmo_size() const { return vmo_size_; }

 private:
  size_t vmo_size_;
  MiscBehavior behavior_;
  zx::vmo vmo_;
  std::unique_ptr<block_server::FakeServer> server_;
  fidl::ServerEnd<fuchsia_io::Directory> stalled_dir_;
};

class LocalPowerStateControl
    : public fuchsia::hardware::power::statecontrol::testing::Admin_TestBase,
      public component_testing::LocalComponentImpl {
 public:
  explicit LocalPowerStateControl(async_dispatcher_t* dispatcher) : dispatcher_(dispatcher) {}

  ~LocalPowerStateControl() override { ClearExpectations(); }

  // component_testing::LocalComponentImpl methods.
  void OnStart() override {
    ASSERT_EQ(outgoing()->AddPublicService(bindings_.GetHandler(this, dispatcher_)), ZX_OK);
  }

  // fuchsia::hardware::power::statecontrol::Admin methods.
  void NotImplemented_(const std::string& name) override {
    FX_LOGS(ERROR) << "Not implemented " << name;
  }

  void Shutdown(::fuchsia::hardware::power::statecontrol::ShutdownOptions options,
                ShutdownCallback callback) override {
    if (options.has_action() &&
        options.action() == fuchsia::hardware::power::statecontrol::ShutdownAction::REBOOT) {
      expect_reboot_--;
      reboot_complete = true;
    } else if (options.has_action() &&
               options.action() ==
                   fuchsia::hardware::power::statecontrol::ShutdownAction::REBOOT_TO_BOOTLOADER) {
      expect_reboot_bootloader_--;
      reboot_complete = true;
    } else if (options.has_action() &&
               options.action() ==
                   fuchsia::hardware::power::statecontrol::ShutdownAction::REBOOT_TO_RECOVERY) {
      expect_reboot_recovery_--;
      reboot_complete = true;
    }
  }

  void ExpectReboot() { expect_reboot_++; }
  void ExpectRebootBootloader() { expect_reboot_bootloader_++; }
  void ExpectRebootRecovery() { expect_reboot_recovery_++; }

  void ClearExpectations() const {
    ASSERT_EQ(expect_reboot_, 0);
    ASSERT_EQ(expect_reboot_bootloader_, 0);
    ASSERT_EQ(expect_reboot_recovery_, 0);
  }

  std::atomic_bool reboot_complete = false;

 private:
  async_dispatcher_t* dispatcher_;
  fidl::BindingSet<fuchsia::hardware::power::statecontrol::Admin> bindings_;
  int expect_reboot_ = 0;
  int expect_reboot_bootloader_ = 0;
  int expect_reboot_recovery_ = 0;
};

class AdbRebootTest : public gtest::RealLoopFixture {
 public:
  void SetUp() override {
    using namespace component_testing;

    auto builder = RealmBuilder::Create();

    auto local_power_state_control = std::make_unique<LocalPowerStateControl>(dispatcher());
    local_power_state_control_ptr_ = local_power_state_control.get();
    builder.AddLocalChild(
        "power_statecontrol",
        [&, local_power_state_control = std::move(local_power_state_control)]() mutable {
          return std::move(local_power_state_control);
        });

    auto fake_block_device =
        std::make_unique<FakeBlockDeviceComponent>(block_size(), misc_behavior());
    fake_block_device_ptr_ = fake_block_device.get();
    builder.AddLocalChild("block_device",
                          [&, fake_block_device = std::move(fake_block_device)]() mutable {
                            return std::move(fake_block_device);
                          });

    builder.AddChild("adb-reboot", "#meta/adb-reboot.cm");

    builder.AddRoute(
        Route{.capabilities = {Protocol{fuchsia::hardware::power::statecontrol::Admin::Name_}},
              .source = ChildRef{"power_statecontrol"},
              .targets = {ChildRef{"adb-reboot"}}});
    builder.AddRoute(Route{.capabilities = {Directory{
                               .name = "misc", .rights = fuchsia::io::R_STAR_DIR, .path = "/misc"}},
                           .source = ChildRef{"block_device"},
                           .targets = {ChildRef{"adb-reboot"}}});
    builder.AddRoute(Route{
        .capabilities = {Protocol{fidl::DiscoverableProtocolName<fuchsia_hardware_adb::Provider>}},
        .source = ChildRef{"adb-reboot"},
        .targets = {ParentRef()}});
    realm_ = builder.Build(dispatcher());

    auto client_end = realm_->component().Connect<fuchsia_hardware_adb::Provider>();
    ASSERT_TRUE(client_end.is_ok());
    reboot_.Bind(std::move(*client_end), dispatcher());
  }

  void TearDown() override {
    bool complete = false;
    realm_->Teardown([&](fit::result<fuchsia::component::Error> result) { complete = true; });
    RunLoopUntil([&]() { return complete; });
  }

 protected:
  virtual uint32_t block_size() const { return 512; }
  virtual MiscBehavior misc_behavior() const { return MiscBehavior::kNormal; }

  void ExpectRebootFastbootError(zx_status_t expected_error) {
    zx::socket server, client;
    ASSERT_EQ(zx::socket::create(ZX_SOCKET_STREAM, &server, &client), ZX_OK);

    bool callback_complete = false;
    reboot_->ConnectToService({std::move(client), "fastboot"}).ThenExactlyOnce([&](auto& result) {
      callback_complete = true;
      ASSERT_TRUE(result.is_error());
      ASSERT_TRUE(result.error_value().is_domain_error());
      EXPECT_EQ(result.error_value().domain_error(), expected_error);
    });
    RunLoopUntil([&] { return callback_complete; });
    RunLoopUntilIdle();
    EXPECT_FALSE(local_power_state_control_ptr_->reboot_complete.load());
  }

  std::optional<component_testing::RealmRoot> realm_;
  fidl::Client<fuchsia_hardware_adb::Provider> reboot_;
  LocalPowerStateControl* local_power_state_control_ptr_ = nullptr;
  FakeBlockDeviceComponent* fake_block_device_ptr_ = nullptr;
};

TEST_F(AdbRebootTest, Reboot) {
  local_power_state_control_ptr_->ExpectReboot();

  zx::socket server, client;
  ASSERT_EQ(zx::socket::create(ZX_SOCKET_STREAM, &server, &client), ZX_OK);

  bool callback_complete = false;
  reboot_->ConnectToService({std::move(client), ""}).ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    callback_complete = true;
  });
  // Wait for reboot and reply callback to complete.
  RunLoopUntil([&]() {
    return local_power_state_control_ptr_->reboot_complete.load() && callback_complete;
  });
}

TEST_F(AdbRebootTest, RebootBootloader) {
  local_power_state_control_ptr_->ExpectRebootBootloader();

  zx::socket server, client;
  ASSERT_EQ(zx::socket::create(ZX_SOCKET_STREAM, &server, &client), ZX_OK);

  bool callback_complete = false;
  reboot_->ConnectToService({std::move(client), "bootloader"}).ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    callback_complete = true;
  });
  // Wait for reboot and reply callback to complete.
  RunLoopUntil([&]() {
    return local_power_state_control_ptr_->reboot_complete.load() && callback_complete;
  });
}

TEST_F(AdbRebootTest, RebootRecovery) {
  local_power_state_control_ptr_->ExpectRebootRecovery();

  zx::socket server, client;
  ASSERT_EQ(zx::socket::create(ZX_SOCKET_STREAM, &server, &client), ZX_OK);

  bool callback_complete = false;
  reboot_->ConnectToService({std::move(client), "recovery"}).ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    callback_complete = true;
  });
  // Wait for reboot and reply callback to complete.
  RunLoopUntil([&]() {
    return local_power_state_control_ptr_->reboot_complete.load() && callback_complete;
  });
}

class AdbRebootBlockSizeTest : public AdbRebootTest, public testing::WithParamInterface<uint32_t> {
 protected:
  uint32_t block_size() const override { return GetParam(); }
};

TEST_P(AdbRebootBlockSizeTest, RebootFastboot) {
  const size_t vmo_size = fake_block_device_ptr_->vmo_size();
  std::vector<uint8_t> initial(vmo_size, 0xAB);
  fake_block_device_ptr_->WriteVmo(initial.data(), 0, initial.size());

  local_power_state_control_ptr_->ExpectRebootRecovery();

  zx::socket server, client;
  ASSERT_EQ(zx::socket::create(ZX_SOCKET_STREAM, &server, &client), ZX_OK);

  bool callback_complete = false;
  reboot_->ConnectToService({std::move(client), "fastboot"}).ThenExactlyOnce([&](auto& result) {
    EXPECT_TRUE(result.is_ok());
    callback_complete = true;
  });
  // Wait for reboot and reply callback to complete.
  RunLoopUntil([&]() {
    return local_power_state_control_ptr_->reboot_complete.load() && callback_complete;
  });

  android_bootloader_message_t message;
  fake_block_device_ptr_->ReadVmo(&message, 0, sizeof(message));
  ASSERT_STREQ(reinterpret_cast<const char*>(message.command), "boot-recovery");
  ASSERT_STREQ(reinterpret_cast<const char*>(message.recovery), "recovery\n--fastboot\n");

  // Bytes beyond the bootloader message must remain untouched.
  std::vector<uint8_t> trailing(vmo_size - sizeof(message));
  fake_block_device_ptr_->ReadVmo(trailing.data(), sizeof(message), trailing.size());
  EXPECT_EQ(trailing, std::vector<uint8_t>(trailing.size(), 0xAB));
}

INSTANTIATE_TEST_SUITE_P(AdbReboot, AdbRebootBlockSizeTest, testing::Values(512u, 4096u, 65536u));

class AdbRebootUnsupportedBlockSizeTest : public AdbRebootTest {
 protected:
  uint32_t block_size() const override { return 128 * 1024; }
};

TEST_F(AdbRebootUnsupportedBlockSizeTest, RebootFastbootSkipsShutdownOnError) {
  ExpectRebootFastbootError(ZX_ERR_NOT_SUPPORTED);
}

class AdbRebootStagedMiscTimeoutTest : public AdbRebootTest {
 protected:
  MiscBehavior misc_behavior() const override { return MiscBehavior::kStall; }
};

TEST_F(AdbRebootStagedMiscTimeoutTest, RebootFastbootTimesOutAndSkipsShutdown) {
  ExpectRebootFastbootError(ZX_ERR_TIMED_OUT);
}

class AdbRebootClosedMiscTest : public AdbRebootTest {
 protected:
  MiscBehavior misc_behavior() const override { return MiscBehavior::kClose; }
};

TEST_F(AdbRebootClosedMiscTest, RebootFastbootFailsWhenMiscClosesAndSkipsShutdown) {
  ExpectRebootFastbootError(ZX_ERR_PEER_CLOSED);
}

}  // namespace adb_reboot
