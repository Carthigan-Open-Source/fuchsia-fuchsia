// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.hardware.network.driver/cpp/driver/fidl.h>
#include <fidl/fuchsia.hardware.network/cpp/wire_types.h>
#include <fuchsia/hardware/ethernet/cpp/banjo.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/fdf/cpp/arena.h>
#include <lib/fit/defer.h>
#include <zircon/errors.h>
#include <zircon/types.h>

#include <cstddef>
#include <cstdint>
#include <set>

#include <gtest/gtest.h>

#include "src/connectivity/ethernet/drivers/ethernet/netdevice-migration/fixture.h"
#include "src/connectivity/ethernet/drivers/ethernet/netdevice-migration/netdevice_migration.h"
#include "src/lib/testing/predicates/status.h"

namespace {

namespace netdev = fuchsia_hardware_network_driver;

using fuchsia_hardware_network::wire::MacFilterMode;
using netdevice_migration_testing::FakeEthernetImpl;
using netdevice_migration_testing::NetdeviceMigrationDefaultSetupTest;
using netdevice_migration_testing::SetParamCall;

// This test package runs with log_settings.max_severity = "INFO", so any WARN
// or ERROR log emitted by SetMacParam() fails the test.
class NetdeviceMigrationUnplugLogTest : public NetdeviceMigrationDefaultSetupTest {
 protected:
  void SetUp() override {
    ASSERT_NO_FATAL_FAILURE(NetdeviceMigrationDefaultSetupTest::SetUp());
    // Ensure driver logs are routed to the test component's LogSink at
    // <= WARN so max_severity = "INFO" cannot pass vacuously.
    RunWithDriver([](netdevice_migration::NetdeviceMigration& driver) {
      ASSERT_TRUE(driver.has_logger());
      ASSERT_FALSE(driver.logger().IsNoOp());
      ASSERT_LE(driver.logger().GetSeverity(), fdf::WARN);
      ASSERT_TRUE(fdf::Logger::HasGlobalInstance());
      ASSERT_EQ(fdf::Logger::GlobalInstance(), &driver.logger());
    });
  }
};

TEST_F(NetdeviceMigrationUnplugLogTest, SetModeQuietOnOk) {
  ASSERT_NO_FATAL_FAILURE(ExpectSetModeWithStatus(ZX_OK));
}

TEST_F(NetdeviceMigrationUnplugLogTest, SetModeQuietOnIoNotPresent) {
  ASSERT_NO_FATAL_FAILURE(ExpectSetModeWithStatus(ZX_ERR_IO_NOT_PRESENT));
}

TEST_F(NetdeviceMigrationUnplugLogTest, SetModeQuietOnNotSupported) {
  ASSERT_NO_FATAL_FAILURE(ExpectSetModeWithStatus(ZX_ERR_NOT_SUPPORTED));
}

TEST_F(NetdeviceMigrationUnplugLogTest, SetModeQuietOnMixedNotSupportedAndIoNotPresent) {
  fit::deferred_callback clear_handler =
      ScopedEthernetHandler(&FakeEthernetImpl::SetSetParamHandler,
                            [](uint32_t param, int32_t, const uint8_t*, size_t) -> zx_status_t {
                              switch (param) {
                                case ETHERNET_SETPARAM_MULTICAST_PROMISC:
                                case ETHERNET_SETPARAM_MULTICAST_FILTER:
                                  return ZX_ERR_NOT_SUPPORTED;
                                case ETHERNET_SETPARAM_PROMISC:
                                  return ZX_ERR_IO_NOT_PRESENT;
                                default:
                                  ADD_FAILURE() << "Unexpected param: " << param;
                                  return ZX_ERR_INVALID_ARGS;
                              }
                            });

  fdf::Arena arena(0u);
  fdf::WireSyncClient<netdev::MacAddr> mac_addr_client = CreateMacAddrClient();
  ASSERT_OK(mac_addr_client.buffer(arena)->SetMode(MacFilterMode::kMulticastFilter, {}).status());
  EXPECT_EQ(TakeSetParamCalls(), (std::multiset<SetParamCall>{
                                     {
                                         .param = ETHERNET_SETPARAM_MULTICAST_PROMISC,
                                         .value = 0,
                                     },
                                     {
                                         .param = ETHERNET_SETPARAM_PROMISC,
                                         .value = 0,
                                     },
                                     {
                                         .param = ETHERNET_SETPARAM_MULTICAST_FILTER,
                                         .value = 0,
                                     },
                                 }));
  ASSERT_NO_FATAL_FAILURE(AssertDriverIsRunning());
}

}  // namespace
