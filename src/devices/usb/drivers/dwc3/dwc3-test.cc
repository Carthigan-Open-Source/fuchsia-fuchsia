// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/dwc3/dwc3.h"

#include <fidl/fuchsia.hardware.clock/cpp/test_base.h>
#include <fidl/fuchsia.hardware.interconnect/cpp/fidl.h>
#include <fidl/fuchsia.hardware.platform.device/cpp/fidl.h>
#include <fidl/fuchsia.hardware.reset/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.dci/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.phy/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.request/cpp/fidl.h>
#include <fidl/fuchsia.hardware.vreg/cpp/test_base.h>
#include <lib/driver/fake-clock/cpp/fake-clock.h>
#include <lib/driver/fake-reset/cpp/fake-reset.h>
#include <lib/driver/fake-vreg/cpp/fake-vreg.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
#include <lib/fpromise/single_threaded_executor.h>
#include <lib/inspect/cpp/hierarchy.h>
#include <lib/inspect/cpp/inspect.h>
#include <lib/inspect/cpp/reader.h>
#include <lib/sync/cpp/completion.h>

#include <array>
#include <atomic>
#include <initializer_list>
#include <optional>
#include <set>

#include <fake-mmio-reg/fake-mmio-reg.h>
#include <gtest/gtest.h>
#include <usb/descriptors.h>

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

#include "lib/driver/fake-platform-device/cpp/fake-pdev.h"
#include "lib/driver/testing/cpp/driver_test.h"
#include "src/devices/usb/drivers/dwc3/dwc3-regs.h"
#include "src/devices/usb/drivers/dwc3/dwc3-test-fixture.h"
#include "src/devices/usb/drivers/dwc3/dwc3_config.h"
#include "src/lib/testing/predicates/status.h"

namespace dwc3 {

TEST_F(ManagedTestFixture, Dfv2Lifecycle) {
  dut_.RunInNodeContext(
      [&](fdf_testing::TestNode& node) { EXPECT_EQ(node.children().size(), 1UL); });
}

TEST_F(UnmanagedTestFixture, ResourcesManagedInStart) {
  dut_.RunInEnvironmentTypeContext(
      [](Environment& env) { env.usb_phy().set_connection_status_observer_called(true); });

  zx::result start = dut_.StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
    dwc3_config::Config cfg;
    cfg.enable_suspend() = false;
    cfg.bypass_platform_extension() = false;
    args.config(cfg.ToVmo());
  });
  ASSERT_TRUE(start.is_ok());

  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    EXPECT_TRUE(env.vreg().enabled());
    EXPECT_FALSE(env.reset().take_toggled());
    EXPECT_TRUE(env.clock_xo().enabled());
    EXPECT_TRUE(env.clock_sleep().enabled());
    EXPECT_TRUE(env.clock_iface().enabled());
    EXPECT_TRUE(env.clock_core().enabled());
    EXPECT_TRUE(env.clock_utmi().enabled());
    EXPECT_TRUE(env.clock_bus_aggr().enabled());
  });

  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  EXPECT_EQ(dut_.StopDriver().status_value(), ZX_OK);
}

TEST_F(UnmanagedTestFixture, PlatformExtensionBypass) {
  // Verify that when bypass_platform_extension is true, the platform extension is not created,
  // preventing it from making calls to external environment mocks during unit tests.
  dut_.RunInEnvironmentTypeContext(
      [](Environment& env) { env.usb_phy().set_connection_status_observer_called(true); });

  zx::result start = dut_.StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
    dwc3_config::Config cfg;
    cfg.enable_suspend() = false;
    cfg.bypass_platform_extension() = true;
    args.config(cfg.ToVmo());
  });
  ASSERT_TRUE(start.is_ok());

  dut_.RunInDriverContext(
      [this](Dwc3& drv) { EXPECT_EQ(this->GetPlatformExtension(drv), nullptr); });

  WaitForPhy();

  EXPECT_EQ(dut_.StopDriver().status_value(), ZX_OK);
}

TEST_F(UnmanagedTestFixture, ConnectResetsHardwareWithoutPlatformExtension) {
  auto reset_count = std::make_shared<std::atomic<uint32_t>>(0);
  dut_.RunInEnvironmentTypeContext([this, reset_count](Environment& env) {
    auto& dctl_reg = env.reg_region()[DCTL::Get().addr()];
    dctl_reg.SetWriteCallback([this, reset_count](uint64_t val) {
      if (DCTL::Get().FromValue(static_cast<uint32_t>(val)).CSFTRST() == 1) {
        (*reset_count)++;
      }
      Write_DCTL(static_cast<uint32_t>(val));
    });
  });

  zx::result start = dut_.StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
    dwc3_config::Config cfg;
    cfg.enable_suspend() = false;
    cfg.bypass_platform_extension() = true;
    args.config(cfg.ToVmo());
  });
  ASSERT_TRUE(start.is_ok());

  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  // Init() performs 1 reset at boot, and initial disconnected event performs 1 reset (total 2).
  EXPECT_EQ(2u, reset_count->load());

  dut_.RunInEnvironmentTypeContext([](Environment& env) { env.usb_phy().completion()->Reset(); });

  // Trigger connect event: should trigger ResetHw() when transitioning from !power_on_
  dut_.RunInEnvironmentTypeContext([](Environment& env) { env.usb_phy().TriggerConnection(true); });
  dut_.runtime().RunUntilIdle();
  WaitForPhy();
  EXPECT_EQ(3u, reset_count->load());

  EXPECT_EQ(ZX_OK, dut_.StopDriver().status_value());
}

TEST_F(UnmanagedTestFixture, RedundantConnectSkipsHardwareResetWithoutPlatformExtension) {
  auto reset_count = std::make_shared<std::atomic<uint32_t>>(0);
  dut_.RunInEnvironmentTypeContext([this, reset_count](Environment& env) {
    env.usb_phy().set_initial_connected(true);
    auto& dctl_reg = env.reg_region()[DCTL::Get().addr()];
    dctl_reg.SetWriteCallback([this, reset_count](uint64_t val) {
      if (DCTL::Get().FromValue(static_cast<uint32_t>(val)).CSFTRST() == 1) {
        (*reset_count)++;
      }
      Write_DCTL(static_cast<uint32_t>(val));
    });
  });

  zx::result start = dut_.StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
    dwc3_config::Config cfg;
    cfg.enable_suspend() = false;
    cfg.bypass_platform_extension() = true;
    args.config(cfg.ToVmo());
  });
  ASSERT_TRUE(start.is_ok());

  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  // Init() performs 1 reset; initial connected event skips reset since power_on_ is already true.
  EXPECT_EQ(1u, reset_count->load());

  dut_.RunInEnvironmentTypeContext([](Environment& env) { env.usb_phy().completion()->Reset(); });

  // A redundant connect event while already in powered state should not trigger a hardware reset.
  dut_.RunInEnvironmentTypeContext([](Environment& env) { env.usb_phy().TriggerConnection(true); });
  dut_.runtime().RunUntilIdle();
  WaitForPhy();
  EXPECT_EQ(1u, reset_count->load());

  EXPECT_EQ(ZX_OK, dut_.StopDriver().status_value());
}

TEST_F(UnmanagedTestFixture, DisconnectResetsHardwareWithoutPlatformExtension) {
  auto reset_count = std::make_shared<std::atomic<uint32_t>>(0);
  dut_.RunInEnvironmentTypeContext([this, reset_count](Environment& env) {
    env.usb_phy().set_initial_connected(true);
    auto& dctl_reg = env.reg_region()[DCTL::Get().addr()];
    dctl_reg.SetWriteCallback([this, reset_count](uint64_t val) {
      if (DCTL::Get().FromValue(static_cast<uint32_t>(val)).CSFTRST() == 1) {
        (*reset_count)++;
      }
      Write_DCTL(static_cast<uint32_t>(val));
    });
  });

  zx::result start = dut_.StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
    dwc3_config::Config cfg;
    cfg.enable_suspend() = false;
    cfg.bypass_platform_extension() = true;
    args.config(cfg.ToVmo());
  });
  ASSERT_TRUE(start.is_ok());

  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  // Init() performs 1 reset; initial connected event skips redundant reset since power_on_ is
  // already true.
  EXPECT_EQ(1u, reset_count->load());

  dut_.RunInEnvironmentTypeContext([](Environment& env) { env.usb_phy().completion()->Reset(); });

  // Trigger disconnect event: should trigger ResetHw() on disconnect
  dut_.RunInEnvironmentTypeContext(
      [](Environment& env) { env.usb_phy().TriggerConnection(false); });
  dut_.runtime().RunUntilIdle();
  WaitForPhy();
  EXPECT_EQ(2u, reset_count->load());

  EXPECT_EQ(ZX_OK, dut_.StopDriver().status_value());
}

TEST_F(UnmanagedTestFixture, HotplugCycleResetsHardwareWithoutPlatformExtension) {
  auto reset_count = std::make_shared<std::atomic<uint32_t>>(0);
  dut_.RunInEnvironmentTypeContext([this, reset_count](Environment& env) {
    auto& dctl_reg = env.reg_region()[DCTL::Get().addr()];
    dctl_reg.SetWriteCallback([this, reset_count](uint64_t val) {
      if (DCTL::Get().FromValue(static_cast<uint32_t>(val)).CSFTRST() == 1) {
        (*reset_count)++;
      }
      Write_DCTL(static_cast<uint32_t>(val));
    });
  });

  zx::result start = dut_.StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
    dwc3_config::Config cfg;
    cfg.enable_suspend() = false;
    cfg.bypass_platform_extension() = true;
    args.config(cfg.ToVmo());
  });
  ASSERT_TRUE(start.is_ok());

  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  // Init() reset (1) + initial disconnected reset (1) = 2.
  EXPECT_EQ(2u, reset_count->load());

  dut_.RunInEnvironmentTypeContext([](Environment& env) { env.usb_phy().completion()->Reset(); });

  // 1. Initial connect
  dut_.RunInEnvironmentTypeContext([](Environment& env) { env.usb_phy().TriggerConnection(true); });
  dut_.runtime().RunUntilIdle();
  WaitForPhy();
  EXPECT_EQ(3u, reset_count->load());

  dut_.RunInEnvironmentTypeContext([](Environment& env) { env.usb_phy().completion()->Reset(); });

  // 2. Disconnect (unplug)
  dut_.RunInEnvironmentTypeContext(
      [](Environment& env) { env.usb_phy().TriggerConnection(false); });
  dut_.runtime().RunUntilIdle();
  WaitForPhy();
  EXPECT_EQ(4u, reset_count->load());

  dut_.RunInEnvironmentTypeContext([](Environment& env) { env.usb_phy().completion()->Reset(); });

  // 3. Reconnect (replug)
  dut_.RunInEnvironmentTypeContext([](Environment& env) { env.usb_phy().TriggerConnection(true); });
  dut_.runtime().RunUntilIdle();
  WaitForPhy();
  EXPECT_EQ(5u, reset_count->load());

  EXPECT_EQ(ZX_OK, dut_.StopDriver().status_value());
}

// Verifies that when the device is disconnected and no client has started the controller,
// evaluating Inspect lazy nodes avoids accessing hardware MMIO registers (which may be
// unpowered or clock-gated) and omits hardware register nodes from the Inspect tree.
TEST_F(UnmanagedTestFixture, InspectSkipsMmioWhenPowerOffAndControllerStopped) {
  auto gctl_read_count = InterceptGctlReads();

  ASSERT_OK(StartDriverWithoutPlatformExtension());

  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  // Combination 1: power_on_ = false, controller_started_ = false.
  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    env.usb_phy().completion()->Reset();
    env.usb_phy().TriggerConnection(false);
  });
  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  gctl_read_count->store(0);

  inspect::Hierarchy hierarchy;
  dut_.RunInDriverContext([&](Dwc3& drv) {
    hierarchy =
        fpromise::run_single_threaded(inspect::ReadFromInspector(drv.inspector().inspector()))
            .take_value();
  });
  dut_.runtime().RunUntilIdle();

  const auto* dwc3_node = hierarchy.GetByPath({"dwc3"});
  ASSERT_NE(nullptr, dwc3_node);
  EXPECT_NE(nullptr, dwc3_node->node().get_property<inspect::UintPropertyValue>("time_start"));

  const auto* hw_state =
      dwc3_node->node().get_property<inspect::StringPropertyValue>("hardware_state");
  ASSERT_NE(nullptr, hw_state);
  EXPECT_EQ("powered_off", hw_state->value());

  EXPECT_EQ(nullptr, dwc3_node->GetByPath({"GCTL"}));
  EXPECT_EQ(nullptr, dwc3_node->GetByPath({"GSTS"}));
  EXPECT_EQ(nullptr, dwc3_node->GetByPath({"DCFG"}));
  EXPECT_EQ(nullptr, dwc3_node->GetByPath({"DCTL"}));
  EXPECT_EQ(nullptr, dwc3_node->GetByPath({"DSTS"}));
  EXPECT_EQ(0u, gctl_read_count->load());

  EXPECT_EQ(ZX_OK, dut_.StopDriver().status_value());
}

// Verifies that when PHY power is on (e.g. cable attached or default startup state) but no
// client has started the controller (e.g. peripheral function drivers are not bound),
// Inspect queries skip reading hardware registers to prevent bus faults on idle systems.
TEST_F(UnmanagedTestFixture, InspectSkipsMmioWhenPowerOnAndControllerStopped) {
  auto gctl_read_count = InterceptGctlReads();

  ASSERT_OK(StartDriverWithoutPlatformExtension());

  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  // Combination 2: power_on_ = true, controller_started_ = false.
  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    env.usb_phy().completion()->Reset();
    env.usb_phy().TriggerConnection(true);
  });
  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  gctl_read_count->store(0);

  inspect::Hierarchy hierarchy;
  dut_.RunInDriverContext([&](Dwc3& drv) {
    hierarchy =
        fpromise::run_single_threaded(inspect::ReadFromInspector(drv.inspector().inspector()))
            .take_value();
  });
  dut_.runtime().RunUntilIdle();

  const auto* dwc3_node = hierarchy.GetByPath({"dwc3"});
  ASSERT_NE(nullptr, dwc3_node);
  EXPECT_NE(nullptr, dwc3_node->node().get_property<inspect::UintPropertyValue>("time_start"));

  const auto* hw_state =
      dwc3_node->node().get_property<inspect::StringPropertyValue>("hardware_state");
  ASSERT_NE(nullptr, hw_state);
  EXPECT_EQ("inactive", hw_state->value());

  EXPECT_EQ(nullptr, dwc3_node->GetByPath({"GCTL"}));
  EXPECT_EQ(nullptr, dwc3_node->GetByPath({"GSTS"}));
  EXPECT_EQ(nullptr, dwc3_node->GetByPath({"DCFG"}));
  EXPECT_EQ(nullptr, dwc3_node->GetByPath({"DCTL"}));
  EXPECT_EQ(nullptr, dwc3_node->GetByPath({"DSTS"}));
  EXPECT_EQ(0u, gctl_read_count->load());

  EXPECT_EQ(ZX_OK, dut_.StopDriver().status_value());
}

// Verifies that when the controller was previously started by a client but the cable has
// been unplugged (PHY power off), Inspect queries skip hardware MMIO reads to protect against
// accessing unpowered or halted controller registers.
TEST_F(UnmanagedTestFixture, InspectSkipsMmioWhenPowerOffAndControllerStarted) {
  auto gctl_read_count = InterceptGctlReads();

  ASSERT_OK(StartDriverWithoutPlatformExtension());

  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_TRUE(dci_service.is_ok()) << dci_service.status_string();
  fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};
  ASSERT_OK(dci->StartController().status());

  // Trigger plug in first:
  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    env.usb_phy().completion()->Reset();
    env.usb_phy().TriggerConnection(true);
  });
  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  // Combination 3: power_on_ = false, controller_started_ = true.
  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    env.usb_phy().completion()->Reset();
    env.usb_phy().TriggerConnection(false);
  });
  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  // Reset counter to observe only the subsequent Inspect query.
  gctl_read_count->store(0);

  inspect::Hierarchy hierarchy;
  dut_.RunInDriverContext([&](Dwc3& drv) {
    hierarchy =
        fpromise::run_single_threaded(inspect::ReadFromInspector(drv.inspector().inspector()))
            .take_value();
  });
  dut_.runtime().RunUntilIdle();

  const auto* dwc3_node = hierarchy.GetByPath({"dwc3"});
  ASSERT_NE(nullptr, dwc3_node);
  EXPECT_NE(nullptr, dwc3_node->node().get_property<inspect::UintPropertyValue>("time_start"));

  const auto* hw_state =
      dwc3_node->node().get_property<inspect::StringPropertyValue>("hardware_state");
  ASSERT_NE(nullptr, hw_state);
  EXPECT_EQ("powered_off", hw_state->value());

  EXPECT_EQ(nullptr, dwc3_node->GetByPath({"GCTL"}));
  EXPECT_EQ(nullptr, dwc3_node->GetByPath({"GSTS"}));
  EXPECT_EQ(nullptr, dwc3_node->GetByPath({"DCFG"}));
  EXPECT_EQ(nullptr, dwc3_node->GetByPath({"DCTL"}));
  EXPECT_EQ(nullptr, dwc3_node->GetByPath({"DSTS"}));
  EXPECT_EQ(0u, gctl_read_count->load());

  EXPECT_EQ(ZX_OK, dut_.StopDriver().status_value());
}

// Verifies that when the controller is actively running in peripheral mode with PHY power on
// and a client started, Inspect queries successfully sample hardware registers (GCTL, GSTS,
// DCFG) and record their decoded fields into the Inspect hierarchy.
TEST_F(UnmanagedTestFixture, InspectSamplesMmioWhenPowerOnAndControllerStarted) {
  auto gctl_read_count = InterceptGctlReads();

  ASSERT_OK(StartDriverWithoutPlatformExtension());

  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_TRUE(dci_service.is_ok()) << dci_service.status_string();
  fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};
  ASSERT_OK(dci->StartController().status());

  // Combination 4: power_on_ = true, controller_started_ = true.
  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    env.usb_phy().completion()->Reset();
    env.usb_phy().TriggerConnection(true);
  });
  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  gctl_read_count->store(0);

  inspect::Hierarchy hierarchy;
  dut_.RunInDriverContext([&](Dwc3& drv) {
    hierarchy =
        fpromise::run_single_threaded(inspect::ReadFromInspector(drv.inspector().inspector()))
            .take_value();
  });
  dut_.runtime().RunUntilIdle();

  const auto* dwc3_node = hierarchy.GetByPath({"dwc3"});
  ASSERT_NE(nullptr, dwc3_node);
  EXPECT_NE(nullptr, dwc3_node->node().get_property<inspect::UintPropertyValue>("time_start"));
  EXPECT_EQ(nullptr,
            dwc3_node->node().get_property<inspect::StringPropertyValue>("hardware_state"));
  EXPECT_NE(nullptr, dwc3_node->GetByPath({"GCTL"}));
  EXPECT_NE(nullptr, dwc3_node->GetByPath({"GSTS"}));
  EXPECT_NE(nullptr, dwc3_node->GetByPath({"DCFG"}));
  EXPECT_NE(nullptr, dwc3_node->GetByPath({"DCTL"}));
  EXPECT_NE(nullptr, dwc3_node->GetByPath({"DSTS"}));
  EXPECT_GT(gctl_read_count->load(), 0u);

  EXPECT_EQ(ZX_OK, dut_.StopDriver().status_value());
}

TEST_F(UnmanagedTestFixture, Dfv2HwResetTimeout) {
  stuck_reset_test_.store(true);
  dut_.RunInEnvironmentTypeContext(
      [](Environment& env) { env.usb_phy().set_expect_connection_status_observer_call(false); });
  zx::result start = dut_.StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
    dwc3_config::Config cfg;
    cfg.enable_suspend() = false;
    cfg.bypass_platform_extension() = true;
    args.config(cfg.ToVmo());
  });
  ASSERT_TRUE(start.is_error());
  ASSERT_EQ(start.error_value(), ZX_ERR_TIMED_OUT);

  dut_.RunInNodeContext(
      [&](fdf_testing::TestNode& node) { EXPECT_EQ(node.children().size(), 0UL); });

  // The dfv2 driver did not start, nothing to stop.
}

TEST_F(ManagedTestFixture, TestInspectMetrics) {
  namespace fdescriptor = fuchsia_hardware_usb_descriptor;
  const uint8_t ep_num = UsbAddressToEpNum(0x02);

  // Dynamic cable connection triggers automatic core wake-up and soft reset.
  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    // Mock GHWPARAMS0 to return MDWIDTH = 2 (128-bit = 16 bytes)
    auto& ghwparams0 = env.reg_region()[GHWPARAMS0::Get().addr()];
    ghwparams0.SetReadCallback([]() -> uint32_t {
      return GHWPARAMS0::Get().FromValue(0).set_DWC_USB31_MDWIDTH(2).reg_value();
    });

    // Mock GRXFIFOSIZ for FIFO 0 to have depth 64 (1024 bytes)
    auto& grxfifosiz0 = env.reg_region()[GRXFIFOSIZ::Get(0).addr()];
    grxfifosiz0.SetReadCallback(
        []() -> uint32_t { return GRXFIFOSIZ::Get(0).FromValue(0).set_RXFDEP(64).reg_value(); });
  });
  TriggerConnectionPlugIn(fdescriptor::UsbSpeed::kSuper);

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_TRUE(dci_service.is_ok())
      << "Failed to connect to UsbDciService: " << dci_service.status_string();
  fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};

  fdescriptor::wire::UsbEndpointDescriptor ep_desc{
      .b_length = sizeof(fdescriptor::wire::UsbEndpointDescriptor),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = 0x02,  // EP 2 OUT
      .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
      .w_max_packet_size = 1024,
      .b_interval = 0,
  };
  fdescriptor::wire::UsbSsEpCompDescriptor ss_comp_desc{
      .b_length = sizeof(fdescriptor::wire::UsbSsEpCompDescriptor),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kSsEpCompanion),
      .b_max_burst = 0,
      .bm_attributes = 0,
      .w_bytes_per_interval = 0,
  };

  auto config_res = dci->ConfigureEndpoint(ep_desc, ss_comp_desc);
  ASSERT_TRUE(config_res.ok()) << "ConfigureEndpoint transport failed: "
                               << config_res.status_string();
  ASSERT_TRUE(config_res.value().is_ok()) << "ConfigureEndpoint protocol failed: "
                                          << zx_status_get_string(config_res.value().error_value());

  auto endpoints = fidl::CreateEndpoints<fuchsia_hardware_usb_endpoint::Endpoint>();
  ASSERT_TRUE(endpoints.is_ok()) << "Failed to create Endpoint channel endpoints: "
                                 << endpoints.status_string();
  auto [client_end, server_end] = std::move(*endpoints);

  auto conn_res = dci->ConnectToEndpoint(0x02, std::move(server_end));
  ASSERT_TRUE(conn_res.ok()) << "ConnectToEndpoint transport failed: " << conn_res.status_string();
  ASSERT_TRUE(conn_res.value().is_ok()) << "ConnectToEndpoint protocol failed: "
                                        << zx_status_get_string(conn_res.value().error_value());

  fidl::WireSyncClient<fuchsia_hardware_usb_endpoint::Endpoint> ep_client{std::move(client_end)};

  fidl::Arena arena;
  fidl::VectorView<fuchsia_hardware_usb_endpoint::wire::VmoInfo> vmo_infos(arena, 1);
  vmo_infos[0] =
      fuchsia_hardware_usb_endpoint::wire::VmoInfo::Builder(arena).id(1).size(4096).Build();

  auto reg_res = ep_client->RegisterVmos(vmo_infos);
  ASSERT_TRUE(reg_res.ok()) << "RegisterVmos transport failed: " << reg_res.status_string();

  fidl::VectorView<fuchsia_hardware_usb_request::wire::BufferRegion> regions(arena, 1);
  regions[0] = fuchsia_hardware_usb_request::wire::BufferRegion::Builder(arena)
                   .vmo_id(1)
                   .offset(0)
                   .size(1024)
                   .Build();

  auto req_info = fuchsia_hardware_usb_request::wire::RequestInfo::WithBulk(
      arena, fuchsia_hardware_usb_request::wire::BulkRequestInfo::Builder(arena).Build());

  fidl::VectorView<fuchsia_hardware_usb_request::wire::Request> reqs(arena, 1);
  reqs[0] = fuchsia_hardware_usb_request::wire::Request::Builder(arena)
                .data(regions)
                .defer_completion(false)
                .information(req_info)
                .Build();

  auto queue_res = ep_client->QueueRequests(reqs);
  ASSERT_TRUE(queue_res.ok()) << "QueueRequests transport failed: " << queue_res.status_string();

  // Synchronize one-way QueueRequests by calling two-way GetInfo.
  auto info_res = ep_client->GetInfo();
  ASSERT_TRUE(info_res.ok()) << "GetInfo failed: " << info_res.status_string();

  dut_.runtime().RunUntilIdle();

  // Trigger hardware interrupts to process queueing.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    TriggerConnectionDone(drv);
    TriggerEpTransferNotReady(drv, ep_num, 0);
  });
  dut_.runtime().RunUntilIdle();

  // Verify metrics during pending transfer (active TRB node exists).
  inspect::Hierarchy pending_hierarchy;
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto& uep = GetUserEndpoint(drv, ep_num);
    EXPECT_EQ(uep.fifo.GetActiveCount(), 1u);

    // Assign hardware Resource ID 1 to the active transfer to prevent teardown panics.
    TriggerEpTransferStarted(drv, ep_num, 1);

    pending_hierarchy =
        fpromise::run_single_threaded(inspect::ReadFromInspector(drv.inspector().inspector()))
            .take_value();
  });

  const auto* pending_dwc3 = pending_hierarchy.GetByPath({"dwc3"});
  ASSERT_NE(pending_dwc3, nullptr)
      << "Inspect root node 'dwc3' was not found in pending hierarchy!";

  std::string ep_node_name = std::format("endpoint-0x{:02x}", ep_num);

  const auto* pending_active_trbs =
      pending_dwc3->GetByPath({"endpoints", ep_node_name, "trb_fifo", "active_trbs"});
  ASSERT_NE(pending_active_trbs, nullptr) << "Active TRBs node was not found in pending hierarchy!";
  const auto* trb0 = pending_active_trbs->GetByPath({"0"});
  ASSERT_NE(trb0, nullptr) << "Pending TRB at index 0 was not found!";

  // Assert existence of TRB fields and check value of hardware_owned.
  const auto* ptr_low = trb0->node().get_property<inspect::UintPropertyValue>("ptr_low");
  ASSERT_NE(ptr_low, nullptr) << "Pending TRB field 'ptr_low' was not found!";
  const auto* ptr_high = trb0->node().get_property<inspect::UintPropertyValue>("ptr_high");
  ASSERT_NE(ptr_high, nullptr) << "Pending TRB field 'ptr_high' was not found!";
  const auto* status = trb0->node().get_property<inspect::UintPropertyValue>("status");
  ASSERT_NE(status, nullptr) << "Pending TRB field 'status' was not found!";
  const auto* control = trb0->node().get_property<inspect::UintPropertyValue>("control");
  ASSERT_NE(control, nullptr) << "Pending TRB field 'control' was not found!";

  const auto* hwo = trb0->node().get_property<inspect::BoolPropertyValue>("hardware_owned");
  ASSERT_NE(hwo, nullptr) << "Pending TRB field 'hardware_owned' was not found!";
  EXPECT_TRUE(hwo->value());

  // Complete the transfer and evaluate final metrics.
  inspect::Hierarchy completed_hierarchy;
  dut_.RunInDriverContext([&](Dwc3& drv) {
    TriggerEpTransferComplete(drv, ep_num);
    completed_hierarchy =
        fpromise::run_single_threaded(inspect::ReadFromInspector(drv.inspector().inspector()))
            .take_value();
  });
  dut_.runtime().RunUntilIdle();

  const auto* dwc3_node = completed_hierarchy.GetByPath({"dwc3"});
  ASSERT_NE(dwc3_node, nullptr) << "Inspect root node 'dwc3' was not found in completed hierarchy!";

  const auto* time_start = dwc3_node->node().get_property<inspect::UintPropertyValue>("time_start");
  ASSERT_NE(time_start, nullptr) << "Root node property 'time_start' was not found!";

  const auto* history_node = dwc3_node->GetByPath({"event_history"});
  ASSERT_NE(history_node, nullptr) << "Inspect node 'event_history' was not found!";

  bool found_real_event = false;
  for (const auto& child : history_node->children()) {
    const auto* event_msg = child.node().get_property<inspect::StringPropertyValue>("event");
    if (event_msg != nullptr &&
        event_msg->value().find("USB Connection Done") != std::string::npos) {
      found_real_event = true;
      break;
    }
  }
  EXPECT_TRUE(found_real_event);

  const auto* endpoints_node = dwc3_node->GetByPath({"endpoints"});
  ASSERT_NE(endpoints_node, nullptr) << "Inspect node 'endpoints' was not found!";

  const auto* ep2_out = endpoints_node->GetByPath({ep_node_name});
  ASSERT_NE(ep2_out, nullptr) << "Endpoint node '" << ep_node_name
                              << "' was not found in completed hierarchy!";

  const auto* type = ep2_out->node().get_property<inspect::UintPropertyValue>("type");
  ASSERT_NE(type, nullptr) << "Endpoint 'type' property was not found!";
  EXPECT_EQ(type->value(),
            static_cast<uint64_t>(fidl::ToUnderlying(fdescriptor::EndpointType::kBulk)));

  const auto* enabled = ep2_out->node().get_property<inspect::BoolPropertyValue>("enabled");
  ASSERT_NE(enabled, nullptr) << "Endpoint 'enabled' property was not found!";
  EXPECT_TRUE(enabled->value());

  const auto* transfers =
      ep2_out->node().get_property<inspect::UintPropertyValue>("total_transfers");
  ASSERT_NE(transfers, nullptr) << "Endpoint 'total_transfers' property was not found!";
  EXPECT_EQ(transfers->value(), 1u);

  const auto* bytes = ep2_out->node().get_property<inspect::UintPropertyValue>("total_bytes");
  ASSERT_NE(bytes, nullptr) << "Endpoint 'total_bytes' property was not found!";
  EXPECT_EQ(bytes->value(), 1024u);

  const auto* fifo_node = ep2_out->GetByPath({"trb_fifo"});
  ASSERT_NE(fifo_node, nullptr) << "TRB FIFO inspect node 'trb_fifo' was not found!";

  const auto* total_slots =
      fifo_node->node().get_property<inspect::UintPropertyValue>("total_slots");
  ASSERT_NE(total_slots, nullptr) << "FIFO property 'total_slots' was not found!";
  EXPECT_GT(total_slots->value(), 0u);

  const auto* active_trbs = fifo_node->GetByPath({"active_trbs"});
  EXPECT_EQ(active_trbs, nullptr);
}

TEST_F(ManagedTestFixture, TestStopEventsMasksInterrupts) {
  auto evntintrptmask = std::make_shared<std::atomic<uint32_t>>(0);
  auto gevntcount = std::make_shared<std::atomic<uint32_t>>(0);
  auto gevntcount_reads = std::make_shared<std::atomic<uint32_t>>(0);

  // Use RAII guard to guarantee register callback cleanup on scope exit regardless of assertions.
  auto cleanup_callbacks = fit::defer([&]() {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      env.reg_region()[GEVNTSIZ::Get(0).addr()].SetWriteCallback([](uint64_t) {});
      env.reg_region()[GEVNTCOUNT::Get(0).addr()].SetReadCallback([]() -> uint32_t { return 0; });
      env.reg_region()[GEVNTCOUNT::Get(0).addr()].SetWriteCallback([](uint64_t) {});
    });
  });

  dut_.RunInEnvironmentTypeContext(
      [evntintrptmask, gevntcount, gevntcount_reads](Environment& env) {
        auto& gevntsiz = env.reg_region()[GEVNTSIZ::Get(0).addr()];
        gevntsiz.SetWriteCallback([evntintrptmask](uint64_t val) {
          evntintrptmask->store(
              GEVNTSIZ::Get(0).FromValue(static_cast<uint32_t>(val)).EVNTINTRPTMASK());
        });

        auto& gevntcount_reg = env.reg_region()[GEVNTCOUNT::Get(0).addr()];
        gevntcount_reg.SetReadCallback([gevntcount_reads]() -> uint32_t {
          // Simulate 32 bytes of pending events.
          if (gevntcount_reads->fetch_add(1) == 0) {
            return 32;
          }
          return 0;  // Return 0 on subsequent reads to exit while loop.
        });
        gevntcount_reg.SetWriteCallback([gevntcount](uint64_t val) {
          // Capture the count that was written back to clear the pending events.
          gevntcount->store(GEVNTCOUNT::Get(0).FromValue(static_cast<uint32_t>(val)).EVNTCOUNT());
        });
      });

  namespace fdescriptor = fuchsia_hardware_usb_descriptor;
  TriggerConnectionPlugIn(fdescriptor::UsbSpeed::kSuper);
  dut_.runtime().RunUntilIdle();

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_TRUE(dci_service.is_ok());
  fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};

  auto res = dci->StopController();
  ASSERT_TRUE(res.ok());

  // Wait for the operations on the driver thread to finish
  dut_.runtime().RunUntilIdle();

  EXPECT_EQ(evntintrptmask->load(), 1u);
  EXPECT_EQ(gevntcount->load(), 32u);
}

TEST_F(ManagedTestFixture, ConfigureEndpoint_FifoTooSmall) {
  namespace fdescriptor = fuchsia_hardware_usb_descriptor;

  // Dynamic cable connection triggers automatic core wake-up and soft reset.
  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    // Mock GHWPARAMS0 to return MDWIDTH = 2 (128-bit = 16 bytes)
    auto& ghwparams0 = env.reg_region()[GHWPARAMS0::Get().addr()];
    ghwparams0.SetReadCallback([]() -> uint32_t {
      return GHWPARAMS0::Get().FromValue(0).set_DWC_USB31_MDWIDTH(2).reg_value();
    });

    // Mock GTXFIFOSIZ for FIFO 1 to have depth 8 (128 bytes)
    auto& gtxfifosiz1 = env.reg_region()[GTXFIFOSIZ::Get(1).addr()];
    gtxfifosiz1.SetReadCallback(
        []() -> uint32_t { return GTXFIFOSIZ::Get(1).FromValue(0).set_TXFDEP(8).reg_value(); });
  });
  TriggerConnectionPlugIn(fdescriptor::UsbSpeed::kSuper);

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_TRUE(dci_service.is_ok())
      << "Failed to connect to UsbDciService: " << dci_service.status_string();
  fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};

  // Configure EP1 IN (0x81) with max packet size 512 (which is > 128)
  fdescriptor::wire::UsbEndpointDescriptor ep_desc;
  ep_desc.b_endpoint_address = 0x81;
  ep_desc.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk);
  ep_desc.w_max_packet_size = 512;
  ep_desc.b_interval = 0;

  auto result = dci->ConfigureEndpoint(ep_desc, {});
  ASSERT_TRUE(result.ok()) << "ConfigureEndpoint transport failed: " << result.status_string();
  ASSERT_TRUE(result.value().is_error());
  EXPECT_EQ(result.value().error_value(), ZX_ERR_INVALID_ARGS);
}
TEST_F(ManagedTestFixture, ConfigureEndpoint_FifoSufficient) {
  namespace fdescriptor = fuchsia_hardware_usb_descriptor;

  // Dynamic cable connection triggers automatic core wake-up and soft reset.
  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    // Mock GHWPARAMS0 to return MDWIDTH = 2 (128-bit = 16 bytes)
    auto& ghwparams0 = env.reg_region()[GHWPARAMS0::Get().addr()];
    ghwparams0.SetReadCallback([]() -> uint32_t {
      return GHWPARAMS0::Get().FromValue(0).set_DWC_USB31_MDWIDTH(2).reg_value();
    });

    // Mock GTXFIFOSIZ for FIFO 1 to have depth 32 (512 bytes)
    auto& gtxfifosiz1 = env.reg_region()[GTXFIFOSIZ::Get(1).addr()];
    gtxfifosiz1.SetReadCallback(
        []() -> uint32_t { return GTXFIFOSIZ::Get(1).FromValue(0).set_TXFDEP(32).reg_value(); });
  });
  TriggerConnectionPlugIn(fdescriptor::UsbSpeed::kSuper);

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_TRUE(dci_service.is_ok())
      << "Failed to connect to UsbDciService: " << dci_service.status_string();
  fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};

  // Configure EP1 IN (0x81) with max packet size 512 (which is == 512)
  fdescriptor::wire::UsbEndpointDescriptor ep_desc;
  ep_desc.b_endpoint_address = 0x81;
  ep_desc.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk);
  ep_desc.w_max_packet_size = 512;
  ep_desc.b_interval = 0;

  auto result = dci->ConfigureEndpoint(ep_desc, {});
  ASSERT_TRUE(result.ok()) << "ConfigureEndpoint transport failed: " << result.status_string();
  ASSERT_TRUE(result.value().is_ok())
      << "ConfigureEndpoint failed: " << zx_status_get_string(result.value().error_value());
}

TEST_F(ManagedTestFixture, ConfigureEndpoint_FifoIndexOob) {
  namespace fdescriptor = fuchsia_hardware_usb_descriptor;

  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    // Mock GHWPARAMS3 to return DWC_USB31_NUM_IN_EPS = 4 (EP0 to EP3 IN)
    auto& ghwparams3 = env.reg_region()[GHWPARAMS3::Get().addr()];
    ghwparams3.SetReadCallback([]() -> uint32_t {
      return GHWPARAMS3::Get().FromValue(0).set_DWC_USB31_NUM_IN_EPS(4).reg_value();
    });
  });
  TriggerConnectionPlugIn(fdescriptor::UsbSpeed::kSuper);

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_TRUE(dci_service.is_ok())
      << "Failed to connect to UsbDciService: " << dci_service.status_string();
  fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};

  // Configure EP10 IN (0x8A) -> fifo_num = 5.
  // Since DWC_USB31_NUM_IN_EPS is 4, fifo_num 5 is OOB.
  fdescriptor::wire::UsbEndpointDescriptor ep_desc;
  ep_desc.b_endpoint_address = 0x8A;
  ep_desc.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk);
  ep_desc.w_max_packet_size = 512;
  ep_desc.b_interval = 0;

  auto result = dci->ConfigureEndpoint(ep_desc, {});
  ASSERT_TRUE(result.ok()) << "ConfigureEndpoint transport failed: " << result.status_string();
  ASSERT_TRUE(result.value().is_error());
  EXPECT_EQ(result.value().error_value(), ZX_ERR_INVALID_ARGS);
}

TEST_F(ManagedTestFixture, ConfigureEndpoint_RxFifoTooSmall) {
  namespace fdescriptor = fuchsia_hardware_usb_descriptor;

  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    // Mock GHWPARAMS0 to return MDWIDTH = 2 (128-bit = 16 bytes)
    auto& ghwparams0 = env.reg_region()[GHWPARAMS0::Get().addr()];
    ghwparams0.SetReadCallback([]() -> uint32_t {
      return GHWPARAMS0::Get().FromValue(0).set_DWC_USB31_MDWIDTH(2).reg_value();
    });

    // Mock GRXFIFOSIZ for FIFO 0 to have depth 8 (128 bytes)
    auto& grxfifosiz0 = env.reg_region()[GRXFIFOSIZ::Get(0).addr()];
    grxfifosiz0.SetReadCallback(
        []() -> uint32_t { return GRXFIFOSIZ::Get(0).FromValue(0).set_RXFDEP(8).reg_value(); });
  });
  TriggerConnectionPlugIn(fdescriptor::UsbSpeed::kSuper);

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_TRUE(dci_service.is_ok())
      << "Failed to connect to UsbDciService: " << dci_service.status_string();
  fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};

  // Configure EP1 OUT (0x01) with max packet size 512 (which is > 128)
  fdescriptor::wire::UsbEndpointDescriptor ep_desc;
  ep_desc.b_endpoint_address = 0x01;
  ep_desc.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk);
  ep_desc.w_max_packet_size = 512;
  ep_desc.b_interval = 0;

  auto result = dci->ConfigureEndpoint(ep_desc, {});
  ASSERT_TRUE(result.ok()) << "ConfigureEndpoint transport failed: " << result.status_string();
  ASSERT_TRUE(result.value().is_error());
  EXPECT_EQ(result.value().error_value(), ZX_ERR_INVALID_ARGS);
}

TEST_F(ManagedTestFixture, ConfigureEndpoint_RxFifoSufficient) {
  namespace fdescriptor = fuchsia_hardware_usb_descriptor;

  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    // Mock GHWPARAMS0 to return MDWIDTH = 2 (128-bit = 16 bytes)
    auto& ghwparams0 = env.reg_region()[GHWPARAMS0::Get().addr()];
    ghwparams0.SetReadCallback([]() -> uint32_t {
      return GHWPARAMS0::Get().FromValue(0).set_DWC_USB31_MDWIDTH(2).reg_value();
    });

    // Mock GRXFIFOSIZ for FIFO 0 to have depth 32 (512 bytes)
    auto& grxfifosiz0 = env.reg_region()[GRXFIFOSIZ::Get(0).addr()];
    grxfifosiz0.SetReadCallback(
        []() -> uint32_t { return GRXFIFOSIZ::Get(0).FromValue(0).set_RXFDEP(32).reg_value(); });
  });
  TriggerConnectionPlugIn(fdescriptor::UsbSpeed::kSuper);

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_TRUE(dci_service.is_ok())
      << "Failed to connect to UsbDciService: " << dci_service.status_string();
  fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};

  // Configure EP1 OUT (0x01) with max packet size 512 (which is == 512)
  fdescriptor::wire::UsbEndpointDescriptor ep_desc;
  ep_desc.b_endpoint_address = 0x01;
  ep_desc.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk);
  ep_desc.w_max_packet_size = 512;
  ep_desc.b_interval = 0;

  auto result = dci->ConfigureEndpoint(ep_desc, {});
  ASSERT_TRUE(result.ok()) << "ConfigureEndpoint transport failed: " << result.status_string();
  ASSERT_TRUE(result.value().is_ok())
      << "ConfigureEndpoint failed: " << zx_status_get_string(result.value().error_value());
}

TEST_F(ManagedTestFixture, ConfigureEndpoint_InvalidMaxPacketSize) {
  namespace fdescriptor = fuchsia_hardware_usb_descriptor;

  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    // Mock GHWPARAMS0 to return MDWIDTH = 2 (128-bit = 16 bytes)
    auto& ghwparams0 = env.reg_region()[GHWPARAMS0::Get().addr()];
    ghwparams0.SetReadCallback([]() -> uint32_t {
      return GHWPARAMS0::Get().FromValue(0).set_DWC_USB31_MDWIDTH(2).reg_value();
    });

    // Mock GRXFIFOSIZ for FIFO 0 to have depth 256 (4096 bytes), so that only the max packet size
    // validation can reject the descriptors below.
    auto& grxfifosiz0 = env.reg_region()[GRXFIFOSIZ::Get(0).addr()];
    grxfifosiz0.SetReadCallback(
        []() -> uint32_t { return GRXFIFOSIZ::Get(0).FromValue(0).set_RXFDEP(256).reg_value(); });
  });
  TriggerConnectionPlugIn(fdescriptor::UsbSpeed::kSuper);

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_TRUE(dci_service.is_ok())
      << "Failed to connect to UsbDciService: " << dci_service.status_string();
  fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};

  auto configure = [&](uint16_t w_max_packet_size) {
    fdescriptor::wire::UsbEndpointDescriptor ep_desc;
    ep_desc.b_endpoint_address = 0x01;
    ep_desc.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk);
    ep_desc.w_max_packet_size = w_max_packet_size;
    ep_desc.b_interval = 0;
    return dci->ConfigureEndpoint(ep_desc, {});
  };

  // EP1 OUT (0x01) with a max packet size of 0 (including 0 with only the high-bandwidth mult
  // bits set), or above the USB limit of 1024, must be rejected before the endpoint is enabled.
  for (uint16_t w_max_packet_size : std::initializer_list<uint16_t>{0x0000, 0x0800, 0x0401}) {
    SCOPED_TRACE(w_max_packet_size);
    auto result = configure(w_max_packet_size);
    ASSERT_TRUE(result.ok()) << "ConfigureEndpoint transport failed: " << result.status_string();
    ASSERT_TRUE(result.value().is_error());
    EXPECT_EQ(result.value().error_value(), ZX_ERR_INVALID_ARGS);
  }

  // An invalid descriptor is rejected even if the endpoint is already configured.
  {
    auto result = configure(512);
    ASSERT_TRUE(result.ok()) << "ConfigureEndpoint transport failed: " << result.status_string();
    ASSERT_TRUE(result.value().is_ok())
        << "ConfigureEndpoint failed: " << zx_status_get_string(result.value().error_value());
  }
  {
    auto result = configure(0);
    ASSERT_TRUE(result.ok()) << "ConfigureEndpoint transport failed: " << result.status_string();
    ASSERT_TRUE(result.value().is_error());
    EXPECT_EQ(result.value().error_value(), ZX_ERR_INVALID_ARGS);
  }
}

TEST_F(UnmanagedTestFixture, GetHardwareInfo) {
  namespace fdescriptor = fuchsia_hardware_usb_descriptor;

  // Mock GHWPARAMS0 and GTXFIFOSIZ before starting the driver so InitHardwareInfo()
  // caches the mocked endpoint limits during Init().
  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    // Mock GHWPARAMS0 to return MDWIDTH = 2 (128-bit = 16 bytes)
    auto& ghwparams0 = env.reg_region()[GHWPARAMS0::Get().addr()];
    ghwparams0.SetReadCallback([]() -> uint32_t {
      return GHWPARAMS0::Get().FromValue(0).set_DWC_USB31_MDWIDTH(2).reg_value();
    });

    // Mock GTXFIFOSIZ for FIFO 1 and 2
    auto& gtxfifosiz1 = env.reg_region()[GTXFIFOSIZ::Get(1).addr()];
    gtxfifosiz1.SetReadCallback(
        []() -> uint32_t { return GTXFIFOSIZ::Get(1).FromValue(0).set_TXFDEP(256).reg_value(); });
    auto& gtxfifosiz2 = env.reg_region()[GTXFIFOSIZ::Get(2).addr()];
    gtxfifosiz2.SetReadCallback(
        []() -> uint32_t { return GTXFIFOSIZ::Get(2).FromValue(0).set_TXFDEP(128).reg_value(); });
  });

  ASSERT_OK(StartDriverWithoutPlatformExtension());

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_TRUE(dci_service.is_ok())
      << "Failed to connect to UsbDciService: " << dci_service.status_string();
  fidl::SyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};

  // Hardware info is cached at Init() time and must succeed even when unpowered / disconnected.
  auto result = dci->GetHardwareInfo();
  ASSERT_TRUE(result.is_ok()) << "GetHardwareInfo failed: "
                              << result.error_value().FormatDescription();

  auto& info = result.value().info();
  ASSERT_TRUE(info.endpoints().has_value());
  // 15 IN endpoints + 15 OUT endpoints = 30
  EXPECT_EQ(info.endpoints()->size(), 30u);

  std::set<uint8_t> actual_eps;
  std::set<uint8_t> expected_eps;
  for (uint8_t i = 1; i <= 15; i++) {
    expected_eps.insert(i);         // OUT
    expected_eps.insert(0x80 | i);  // IN
  }

  bool found_ep1_in = false;
  bool found_ep2_in = false;
  for (auto& ep : info.endpoints().value()) {
    ASSERT_TRUE(ep.ep_address().has_value());
    actual_eps.insert(ep.ep_address().value());

    // Verify supported types (Bulk and Interrupt)
    ASSERT_TRUE(ep.supported_types().has_value());
    EXPECT_EQ(ep.supported_types()->size(), 2u);

    auto& st_bulk = ep.supported_types().value()[0];
    auto& st_intr = ep.supported_types().value()[1];

    EXPECT_EQ(st_bulk.endpoint_type().value_or(fdescriptor::EndpointType::kControl),
              fdescriptor::EndpointType::kBulk);
    EXPECT_EQ(st_intr.endpoint_type().value_or(fdescriptor::EndpointType::kControl),
              fdescriptor::EndpointType::kInterrupt);

    if (ep.ep_address().value() == 0x81) {
      EXPECT_EQ(st_bulk.max_packet_size_limit().value_or(0), 4096u);
      found_ep1_in = true;
    } else if (ep.ep_address().value() == 0x82) {
      EXPECT_EQ(st_bulk.max_packet_size_limit().value_or(0), 2048u);
      found_ep2_in = true;
    } else if (ep.ep_address().value() & 0x80) {
      // Other IN EPs
      EXPECT_EQ(st_bulk.max_packet_size_limit().value_or(0), 0u);
    } else {
      // OUT EPs
      EXPECT_EQ(st_bulk.max_packet_size_limit().value_or(0), 1024u);
    }
  }
  EXPECT_EQ(actual_eps, expected_eps);
  EXPECT_TRUE(found_ep1_in);
  EXPECT_TRUE(found_ep2_in);
  EXPECT_EQ(info.supports_dynamic_ep_sizing().value_or(true), false);

  // Dynamic cable connection triggers automatic core wake-up and soft reset.
  TriggerConnectionPlugIn(fdescriptor::UsbSpeed::kSuper);

  // Query again when connected: cached hardware info remains valid and consistent.
  auto result_connected = dci->GetHardwareInfo();
  ASSERT_TRUE(result_connected.is_ok())
      << "GetHardwareInfo connected failed: " << result_connected.error_value().FormatDescription();
  EXPECT_EQ(result_connected.value().info().endpoints()->size(), expected_eps.size());

  EXPECT_OK(dut_.StopDriver().status_value());
}

struct Param {
  // Full core_id + versioning information.
  uint32_t version_register;

  // True if the driver is expected to start.
  bool should_start;

  // True if DEPCMD.CLEARPENDIN (DWC_usb3 >= 2.60a or DWC_usb31) is supported.
  bool supports_clear_pend_in = false;
};

// clang-format off
const auto kCases = testing::Values(
    Param{0x00000000, false},
    Param{0xffffffff, false},
    Param{0x5500101a, false},
    Param{0x5532101a, false},
    Param{0x5533101a, true, false},
    Param{0x5533101a, true, false},
    Param{0x5533308a, true, true},
    Param{0x5533309a, true, true},
    Param{0x5533309b, true, true},
    Param{0x5533310a, true, true},
    Param{0x5533310b, true, true},
    Param{0x5533311a, true, true},
    Param{0x55333110, true, true},
    Param{0x5533401a, true, true},
    Param{0x5534101a, false},  // 5534 is invalid core id.
    Param{0x5533250a, true, false},
    Param{0x5533260a, true, true},
    Param{0x3331100a, true, true});
// clang-format on

using Parameterized = TestFixture<false, testing::TestWithParam<Param>>;

TEST_P(Parameterized, TestHwVersion) {
  Param p{GetParam()};

  ver_number_ = p.version_register;
  if (!p.should_start) {
    dut_.RunInEnvironmentTypeContext(
        [](Environment& env) { env.usb_phy().set_expect_connection_status_observer_call(false); });
  }

  zx::result start = dut_.StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
    dwc3_config::Config cfg;
    cfg.enable_suspend() = false;
    cfg.bypass_platform_extension() = true;
    args.config(cfg.ToVmo());
  });

  ASSERT_EQ(start.is_ok(), p.should_start);

  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  if (p.should_start) {
    dut_.RunInDriverContext(
        [&](Dwc3& drv) { EXPECT_EQ(drv.supports_clear_pend_in(), p.supports_clear_pend_in); });
    EXPECT_EQ(dut_.StopDriver().status_value(), ZX_OK);
  }
}

// clang-format off
INSTANTIATE_TEST_SUITE_P(
    HwVersioningTest,
    Parameterized,
    kCases,
    [](const testing::TestParamInfo<Parameterized::ParamType>& info) {
      std::stringstream test_name;

      test_name << info.index << "_0x" << std::hex << info.param.version_register
          << (info.param.should_start ? "_START_OK" : "_START_FAIL");

      return test_name.str();
    });
// clang-format on

class InterruptModeration
    : public TestFixture<false, testing::TestWithParam<std::optional<uint32_t>>> {};

const auto kInterruptModerationCases = testing::Values(std::nullopt, 1, 1000, 16383, 16384,
                                                       std::numeric_limits<uint32_t>::max(), 20000);

TEST_P(InterruptModeration, Values) {
  namespace fdescriptor = fuchsia_hardware_usb_descriptor;
  const std::optional<uint32_t> interrupt_moderation_us = GetParam();

  auto devimod_written_flag = std::make_shared<std::atomic<bool>>(false);
  auto devimod_written_val = std::make_shared<std::atomic<uint32_t>>(0);

  // Use RAII guard to guarantee register callback cleanup on scope exit regardless of assertions.
  auto cleanup_callbacks = fit::defer([&]() {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      env.reg_region()[DEVIMOD::Get(0).addr()].SetWriteCallback([](uint64_t) {});
    });
  });

  dut_.RunInEnvironmentTypeContext([interrupt_moderation_us, devimod_written_val,
                                    devimod_written_flag](Environment& env) {
    if (interrupt_moderation_us.has_value()) {
      env.SetInterruptModerationUs(interrupt_moderation_us.value());
    }
    ddk_fake::FakeMmioReg& devimod = env.reg_region()[DEVIMOD::Get(0).addr()];
    devimod.SetWriteCallback([devimod_written_val, devimod_written_flag](uint64_t value) {
      devimod_written_val->store(DEVIMOD::Get(0).FromValue(static_cast<uint32_t>(value)).IMODI());
      devimod_written_flag->store(true);
    });
  });
  zx::result res = dut_.StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
    dwc3_config::Config cfg;
    cfg.enable_suspend() = false;
    cfg.bypass_platform_extension() = true;
    args.config(cfg.ToVmo());
  });
  if (interrupt_moderation_us.has_value() &&
      interrupt_moderation_us.value() > std::numeric_limits<uint16_t>::max() / 4) {
    dut_.RunInEnvironmentTypeContext(
        [](Environment& env) { env.usb_phy().set_expect_connection_status_observer_call(false); });
    ASSERT_STATUS(res, ZX_ERR_OUT_OF_RANGE);
    return;
  }
  ASSERT_OK(res);
  WaitForPhy();

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_OK(dci_service.status_value());
  fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};
  ASSERT_OK(dci->StartController().status());

  TriggerConnectionPlugIn(fdescriptor::UsbSpeed::kSuper);

  // Positively verify that StartPeripheralMode() completed its execution turn and became active.
  dut_.runtime().RunUntil([&]() {
    return dut_.RunInDriverContext<bool>(
        [](Dwc3& drv) { return Dwc3TestHelper::GetPowerOn(drv) && Dwc3TestHelper::IsActive(drv); });
  });

  if (interrupt_moderation_us.has_value() && interrupt_moderation_us.value() != 0) {
    EXPECT_TRUE(devimod_written_flag->load());
    EXPECT_EQ(devimod_written_val->load(), interrupt_moderation_us.value() * 4);
  } else {
    EXPECT_FALSE(devimod_written_flag->load()) << devimod_written_val->load();
  }

  EXPECT_OK(dut_.StopDriver().status_value());
}

INSTANTIATE_TEST_SUITE_P(InterruptModeration, InterruptModeration, kInterruptModerationCases,
                         [](const testing::TestParamInfo<std::optional<uint32_t>>& info)
                             -> std::string {
                           if (!info.param.has_value()) {
                             return "empty";
                           }
                           return std::format("{}", info.param.value());
                         });

TEST_F(UnmanagedTestFixture, FrameLengthAdjustmentSupportedVersion) {
  // Set version to 3.10a
  ver_number_ = 0x5533310a;

  auto gfladj_written_val = std::make_shared<std::atomic<uint32_t>>(0);
  auto gfladj_written_flag = std::make_shared<std::atomic<bool>>(false);

  auto cleanup_callbacks = fit::defer([&]() {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      env.reg_region()[GFLADJ::Get().addr()].SetWriteCallback([](uint64_t) {});
    });
  });

  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    env.SetFrameLengthAdjustment(0xa0, /*refclk_lpm_sel=*/true);
    ddk_fake::FakeMmioReg& gfladj_reg = env.reg_region()[GFLADJ::Get().addr()];
    gfladj_reg.SetWriteCallback([gfladj_written_val, gfladj_written_flag](uint64_t value) {
      gfladj_written_val->store(static_cast<uint32_t>(value));
      gfladj_written_flag->store(true);
    });
  });

  zx::result res = dut_.StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
    dwc3_config::Config cfg;
    cfg.enable_suspend() = false;
    cfg.bypass_platform_extension() = true;
    args.config(cfg.ToVmo());
  });
  ASSERT_OK(res);
  WaitForPhy();

  dut_.RunInDriverContext([&](Dwc3& drv) {
    EXPECT_TRUE(drv.supports_gfladj());
    EXPECT_EQ(drv.fladj(), 0xa0u);
    EXPECT_TRUE(drv.fladj_refclk_lpm_sel());
  });

  EXPECT_TRUE(gfladj_written_flag->load());
  auto written = GFLADJ::Get().FromValue(gfladj_written_val->load());
  EXPECT_EQ(written.GFLADJ_30MHZ(), 0x20u);
  EXPECT_EQ(written.GFLADJ_30MHZ_SDBND_SEL(), 1u);
  EXPECT_EQ(written.GFLADJ_REFCLK_LPM_SEL(), 1u);

  EXPECT_OK(dut_.StopDriver().status_value());
}

TEST_F(UnmanagedTestFixture, FrameLengthAdjustmentZeroValue) {
  // Set version to 3.10a
  ver_number_ = 0x5533310a;

  auto gfladj_written_val = std::make_shared<std::atomic<uint32_t>>(0);
  auto gfladj_written_flag = std::make_shared<std::atomic<bool>>(false);

  auto cleanup_callbacks = fit::defer([&]() {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      env.reg_region()[GFLADJ::Get().addr()].SetWriteCallback([](uint64_t) {});
    });
  });

  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    env.SetFrameLengthAdjustment(0x0, /*refclk_lpm_sel=*/false);
    ddk_fake::FakeMmioReg& gfladj_reg = env.reg_region()[GFLADJ::Get().addr()];
    gfladj_reg.SetWriteCallback([gfladj_written_val, gfladj_written_flag](uint64_t value) {
      gfladj_written_val->store(static_cast<uint32_t>(value));
      gfladj_written_flag->store(true);
    });
  });

  zx::result res = dut_.StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
    dwc3_config::Config cfg;
    cfg.enable_suspend() = false;
    cfg.bypass_platform_extension() = true;
    args.config(cfg.ToVmo());
  });
  ASSERT_OK(res);
  WaitForPhy();

  dut_.RunInDriverContext([&](Dwc3& drv) {
    EXPECT_TRUE(drv.supports_gfladj());
    EXPECT_EQ(drv.fladj(), 0x0u);
    EXPECT_FALSE(drv.fladj_refclk_lpm_sel());
  });

  EXPECT_TRUE(gfladj_written_flag->load());
  auto written = GFLADJ::Get().FromValue(gfladj_written_val->load());
  EXPECT_EQ(written.GFLADJ_30MHZ(), 0x0u);
  EXPECT_EQ(written.GFLADJ_30MHZ_SDBND_SEL(), 1u);
  EXPECT_EQ(written.GFLADJ_REFCLK_LPM_SEL(), 0u);

  EXPECT_OK(dut_.StopDriver().status_value());
}

TEST_F(UnmanagedTestFixture, FrameLengthAdjustmentRefclkLpmSelOnly) {
  // Set version to 3.10a
  ver_number_ = 0x5533310a;

  auto gfladj_written_val = std::make_shared<std::atomic<uint32_t>>(0);
  auto gfladj_written_flag = std::make_shared<std::atomic<bool>>(false);

  auto cleanup_callbacks = fit::defer([&]() {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      env.reg_region()[GFLADJ::Get().addr()].SetWriteCallback([](uint64_t) {});
    });
  });

  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    env.SetFrameLengthAdjustment(std::nullopt, /*refclk_lpm_sel=*/true);
    ddk_fake::FakeMmioReg& gfladj_reg = env.reg_region()[GFLADJ::Get().addr()];
    gfladj_reg.SetWriteCallback([gfladj_written_val, gfladj_written_flag](uint64_t value) {
      gfladj_written_val->store(static_cast<uint32_t>(value));
      gfladj_written_flag->store(true);
    });
  });

  zx::result res = dut_.StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
    dwc3_config::Config cfg;
    cfg.enable_suspend() = false;
    cfg.bypass_platform_extension() = true;
    args.config(cfg.ToVmo());
  });
  ASSERT_OK(res);
  WaitForPhy();

  dut_.RunInDriverContext([&](Dwc3& drv) {
    EXPECT_TRUE(drv.supports_gfladj());
    EXPECT_FALSE(drv.fladj().has_value());
    EXPECT_TRUE(drv.fladj_refclk_lpm_sel());
  });

  EXPECT_TRUE(gfladj_written_flag->load());
  auto written = GFLADJ::Get().FromValue(gfladj_written_val->load());
  EXPECT_EQ(written.GFLADJ_30MHZ(), 0x0u);
  EXPECT_EQ(written.GFLADJ_30MHZ_SDBND_SEL(), 0u);
  EXPECT_EQ(written.GFLADJ_REFCLK_LPM_SEL(), 1u);

  EXPECT_OK(dut_.StopDriver().status_value());
}

TEST_F(UnmanagedTestFixture, FrameLengthAdjustmentUnsupportedVersion) {
  // 1.60a is default, which is prior to 2.50a
  ver_number_ = 0x5533160a;

  auto gfladj_written_flag = std::make_shared<std::atomic<bool>>(false);

  auto cleanup_callbacks = fit::defer([&]() {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      env.reg_region()[GFLADJ::Get().addr()].SetWriteCallback([](uint64_t) {});
    });
  });

  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    env.SetFrameLengthAdjustment(0xa0);
    ddk_fake::FakeMmioReg& gfladj_reg = env.reg_region()[GFLADJ::Get().addr()];
    gfladj_reg.SetWriteCallback(
        [gfladj_written_flag](uint64_t value) { gfladj_written_flag->store(true); });
  });

  zx::result res = dut_.StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
    dwc3_config::Config cfg;
    cfg.enable_suspend() = false;
    cfg.bypass_platform_extension() = true;
    args.config(cfg.ToVmo());
  });
  ASSERT_OK(res);
  WaitForPhy();

  dut_.RunInDriverContext([&](Dwc3& drv) {
    EXPECT_FALSE(drv.supports_gfladj());
    EXPECT_EQ(drv.fladj(), 0xa0u);
  });

  EXPECT_FALSE(gfladj_written_flag->load());

  EXPECT_OK(dut_.StopDriver().status_value());
}

TEST_F(UnmanagedTestFixture, UntypedDictionaryMetadataIgnored) {
  ver_number_ = 0x5533310a;

  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    fuchsia_driver_metadata::Dictionary dictionary{{
        .entries = std::vector<fuchsia_driver_metadata::DictionaryEntry>{
            {{
                .key = "interrupt-moderation-us",
                .value = fuchsia_driver_metadata::DictionaryValue::WithInt64(1000),
            }},
            {{
                .key = "quirk-frame-length-adjustment",
                .value = fuchsia_driver_metadata::DictionaryValue::WithInt64(0xa0),
            }},
            {{
                .key = "gfladj-refclk-lpm-sel-quirk",
                .value = fuchsia_driver_metadata::DictionaryValue::WithBoolean(true),
            }},
            {{
                .key = "interrupt_moderation_us",
                .value = fuchsia_driver_metadata::DictionaryValue::WithInt64(1000),
            }},
            {{
                .key = "quirk_frame_length_adjustment",
                .value = fuchsia_driver_metadata::DictionaryValue::WithInt64(0xa0),
            }},
            {{
                .key = "gfladj_refclk_lpm_sel_quirk",
                .value = fuchsia_driver_metadata::DictionaryValue::WithBoolean(true),
            }},
        },
    }};
    env.AddDictionaryMetadata("fuchsia.driver.metadata.Dictionary", std::move(dictionary));
  });

  ASSERT_OK(StartDriverWithoutPlatformExtension());
  WaitForPhy();

  dut_.RunInDriverContext([](Dwc3& drv) {
    EXPECT_EQ(Dwc3TestHelper::GetInterruptModeration(drv), 0u);
    EXPECT_FALSE(drv.fladj().has_value());
    EXPECT_FALSE(drv.fladj_refclk_lpm_sel());
  });

  EXPECT_OK(dut_.StopDriver().status_value());
}

TEST_F(UnmanagedTestFixture, FrameLengthAdjustmentNoMetadata) {
  ver_number_ = 0x5533310a;

  auto gfladj_written_flag = std::make_shared<std::atomic<bool>>(false);

  auto cleanup_callbacks = fit::defer([&]() {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      env.reg_region()[GFLADJ::Get().addr()].SetWriteCallback([](uint64_t) {});
    });
  });

  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    ddk_fake::FakeMmioReg& gfladj_reg = env.reg_region()[GFLADJ::Get().addr()];
    gfladj_reg.SetWriteCallback(
        [gfladj_written_flag](uint64_t value) { gfladj_written_flag->store(true); });
  });

  zx::result res = dut_.StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
    dwc3_config::Config cfg;
    cfg.enable_suspend() = false;
    cfg.bypass_platform_extension() = true;
    args.config(cfg.ToVmo());
  });
  ASSERT_OK(res);
  WaitForPhy();

  dut_.RunInDriverContext([&](Dwc3& drv) {
    EXPECT_TRUE(drv.supports_gfladj());
    EXPECT_FALSE(drv.fladj().has_value());
  });

  EXPECT_FALSE(gfladj_written_flag->load());

  EXPECT_OK(dut_.StopDriver().status_value());
}

class UnmanagedWakeLeaseTestFixture : public UnmanagedTestFixture {
 protected:
  void VerifyDisconnectHoldsWakeLease(bool bypass_platform_extension) {
    zx::result start = dut_.StartDriverWithCustomStartArgs(
        [bypass_platform_extension](fdf::DriverStartArgs& args) {
          dwc3_config::Config cfg;
          cfg.enable_suspend() = false;
          cfg.bypass_platform_extension() = bypass_platform_extension;
          args.config(cfg.ToVmo());
        });
    ASSERT_OK(start);
    dut_.runtime().RunUntilIdle();
    WaitForPhy();

    dut_.RunInDriverContext([this, bypass_platform_extension](Dwc3& drv) {
      PlatformExtension* ext = this->GetPlatformExtension(drv);
      if (bypass_platform_extension) {
        EXPECT_EQ(ext, nullptr);
      } else {
        ASSERT_NE(ext, nullptr);
        EXPECT_TRUE(ext->PowersDownCoreOnDisconnect());
      }
    });

    FakeUsbDciInterface fake_dci;
    fake_dci.SetDeferSetConnectedFalse(true);
    libsync::Completion set_connected_false_received;
    fake_dci.SetSetConnectedCallback([&](bool connected) {
      if (!connected) {
        set_connected_false_received.Signal();
      }
    });
    auto binding = BindDciInterface(&fake_dci);

    auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
    ASSERT_OK(dci_service.status_value());
    fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};
    ASSERT_OK(dci->StartController().status());

    // Connect and supply a wake lease via the PHY connection watcher.
    zx::eventpair lease_client, lease_peer;
    ASSERT_OK(zx::eventpair::create(0, &lease_client, &lease_peer));

    dut_.RunInEnvironmentTypeContext([](Environment& env) { env.usb_phy().completion()->Reset(); });
    dut_.RunInEnvironmentTypeContext(
        [&](Environment& env) { env.usb_phy().TriggerConnection(true, std::move(lease_client)); });
    dut_.runtime().RunUntilIdle();
    WaitForPhy();

    dut_.RunInDriverContext([](Dwc3& drv) {
      EXPECT_TRUE(Dwc3TestHelper::HasConnectionLease(drv));
      EXPECT_TRUE(Dwc3TestHelper::IsActive(drv));
      EXPECT_TRUE(Dwc3TestHelper::IsPeripheralStarted(drv));
    });
    zx_signals_t observed = 0;
    EXPECT_EQ(lease_peer.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite_past(), &observed),
              ZX_ERR_TIMED_OUT);

    // The initial (disconnected) watcher status already produced one drained report at start-up;
    // measure the disconnect below relative to the counts after the connect.
    size_t disconnected_reports_after_connect = 0;
    dut_.RunInEnvironmentTypeContext([&](Environment& env) {
      EXPECT_EQ(env.usb_phy().connected_reports(), 1u);
      disconnected_reports_after_connect = env.usb_phy().disconnected_reports();
    });

    // Trigger disconnect while fake_dci holds the SetConnected(false) completer.
    dut_.RunInEnvironmentTypeContext([](Environment& env) { env.usb_phy().completion()->Reset(); });
    dut_.RunInEnvironmentTypeContext(
        [](Environment& env) { env.usb_phy().TriggerConnection(false); });
    dut_.runtime().RunUntilIdle();
    ASSERT_TRUE(dut_.runtime().RunWithTimeoutOrUntil(
        [&]() { return set_connected_false_received.signaled(); }, zx::duration::infinite()));
    dut_.runtime().RunUntilIdle();

    ASSERT_TRUE(fake_dci.has_deferred_set_connected());

    // While SetConnected(false) is still in flight, the core clocks/vreg and connection wake lease
    // must remain active so usb-peripheral and bound functions can safely disable endpoints, while
    // is_active() is false and new ConfigureEndpoint / SetStall / ClearStall calls are rejected.
    // The PHY must not yet have been told the core is disconnected, nor may the connection watcher
    // have been re-armed: the PHY takes either as permission to remove the core's clocks, resets
    // and power.
    dut_.RunInDriverContext([](Dwc3& drv) {
      EXPECT_TRUE(Dwc3TestHelper::GetPowerOn(drv));
      EXPECT_FALSE(Dwc3TestHelper::IsActive(drv));
      EXPECT_TRUE(Dwc3TestHelper::HasConnectionLease(drv));
    });
    {
      auto disable_res = dci->DisableEndpoint(0x81);
      ASSERT_OK(disable_res.status());
      EXPECT_TRUE(disable_res->is_ok());

      fdescriptor::wire::UsbEndpointDescriptor ep_desc{
          .b_length = sizeof(fdescriptor::wire::UsbEndpointDescriptor),
          .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
          .b_endpoint_address = 0x81,
          .bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk),
          .w_max_packet_size = 512,
      };
      auto config_res = dci->ConfigureEndpoint(ep_desc, {});
      ASSERT_OK(config_res.status());
      ASSERT_TRUE(config_res->is_error());
      EXPECT_STATUS(config_res->error_value(), ZX_ERR_IO_NOT_PRESENT);

      auto stall_res = dci->EndpointSetStall(0x81);
      ASSERT_OK(stall_res.status());
      ASSERT_TRUE(stall_res->is_error());
      EXPECT_STATUS(stall_res->error_value(), ZX_ERR_IO_NOT_PRESENT);

      auto clear_stall_res = dci->EndpointClearStall(0x81);
      ASSERT_OK(clear_stall_res.status());
      ASSERT_TRUE(clear_stall_res->is_error());
      EXPECT_STATUS(clear_stall_res->error_value(), ZX_ERR_IO_NOT_PRESENT);
    }
    dut_.RunInEnvironmentTypeContext([&](Environment& env) {
      EXPECT_EQ(env.usb_phy().disconnected_reports(), disconnected_reports_after_connect);
      EXPECT_FALSE(env.usb_phy().has_completer());
    });
    observed = 0;
    EXPECT_EQ(lease_peer.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite_past(), &observed),
              ZX_ERR_TIMED_OUT);

    // Once SetConnected(false) completes, DWC3 powers down the core, releases the connection wake
    // lease, and only then notifies the PHY that disconnect teardown has drained and re-arms the
    // connection watcher.
    dut_.RunInDriverContext([&](Dwc3& drv) { fake_dci.CompleteDeferredSetConnected(ZX_OK); });
    dut_.runtime().RunUntilIdle();
    WaitForPhy();

    observed = 0;
    EXPECT_OK(lease_peer.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed));
    EXPECT_NE(observed & ZX_EVENTPAIR_PEER_CLOSED, 0u);
    dut_.RunInEnvironmentTypeContext([&](Environment& env) {
      EXPECT_EQ(env.usb_phy().disconnected_reports(), disconnected_reports_after_connect + 1);
    });

    if (!bypass_platform_extension) {
      dut_.RunInEnvironmentTypeContext([](Environment& env) {
        EXPECT_FALSE(env.vreg().enabled());
        EXPECT_FALSE(env.clock_core().enabled());
      });
    }

    dut_.RunInDriverContext([](Dwc3& drv) {
      EXPECT_FALSE(Dwc3TestHelper::GetPowerOn(drv));
      EXPECT_FALSE(Dwc3TestHelper::HasConnectionLease(drv));
      EXPECT_FALSE(Dwc3TestHelper::IsPeripheralStarted(drv));
    });

    if (!bypass_platform_extension) {
      // Reconnecting after QualcommExtension powered down the core (without ResetHw()) must
      // restart peripheral mode because PowerDownCore() cleared peripheral_started_.
      dut_.RunInEnvironmentTypeContext([](Environment& env) {
        env.usb_phy().completion()->Reset();
        env.usb_phy().TriggerConnection(true);
      });
      dut_.runtime().RunUntilIdle();
      WaitForPhy();
      dut_.RunInDriverContext([](Dwc3& drv) {
        EXPECT_TRUE(Dwc3TestHelper::GetPowerOn(drv));
        EXPECT_TRUE(Dwc3TestHelper::IsPeripheralStarted(drv));
      });
    }

    EXPECT_OK(dut_.StopDriver().status_value());
  }
};

TEST_F(UnmanagedWakeLeaseTestFixture, DisconnectHoldsWakeLeaseNoPlatformExtension) {
  VerifyDisconnectHoldsWakeLease(/*bypass_platform_extension=*/true);
}

TEST_F(UnmanagedWakeLeaseTestFixture, DisconnectHoldsWakeLeaseQualcommPlatformExtension) {
  VerifyDisconnectHoldsWakeLease(/*bypass_platform_extension=*/false);
}

TEST_F(UnmanagedWakeLeaseTestFixture, StopDriverWhileDisconnectInFlightPowersDownCore) {
  dut_.RunInEnvironmentTypeContext([](Environment& env) { env.set_serve_platform_mocks(true); });

  zx::result start = dut_.StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
    dwc3_config::Config cfg;
    cfg.enable_suspend() = false;
    cfg.bypass_platform_extension() = false;
    args.config(cfg.ToVmo());
  });
  ASSERT_OK(start);
  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  FakeUsbDciInterface fake_dci;
  fake_dci.SetDeferSetConnectedFalse(true);
  libsync::Completion set_connected_false_received;
  fake_dci.SetSetConnectedCallback([&](bool connected) {
    if (!connected) {
      set_connected_false_received.Signal();
    }
  });
  auto binding = BindDciInterface(&fake_dci);

  zx::eventpair lease_client, lease_peer;
  ASSERT_OK(zx::eventpair::create(0, &lease_client, &lease_peer));

  dut_.RunInEnvironmentTypeContext([](Environment& env) { env.usb_phy().completion()->Reset(); });
  dut_.RunInEnvironmentTypeContext(
      [&](Environment& env) { env.usb_phy().TriggerConnection(true, std::move(lease_client)); });
  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  dut_.RunInEnvironmentTypeContext([](Environment& env) { env.usb_phy().completion()->Reset(); });
  dut_.RunInEnvironmentTypeContext(
      [](Environment& env) { env.usb_phy().TriggerConnection(false); });
  dut_.runtime().RunUntilIdle();
  ASSERT_TRUE(dut_.runtime().RunWithTimeoutOrUntil(
      [&]() { return set_connected_false_received.signaled(); }, zx::duration::infinite()));
  dut_.runtime().RunUntilIdle();

  ASSERT_TRUE(fake_dci.has_deferred_set_connected());

  // Stopping the driver while SetConnected(false) is still in flight drops the pending FIDL call
  // and synchronously completes the deferred PowerDownCore() before Stop() finishes. The connection
  // watcher is never re-armed after that (the driver is gone), so the fake PHY must not expect a
  // pending hanging get at the end of the test.
  dut_.RunInEnvironmentTypeContext(
      [](Environment& env) { env.usb_phy().set_expect_connection_status_observer_call(false); });
  EXPECT_OK(dut_.StopDriver().status_value());

  zx_signals_t observed = 0;
  EXPECT_OK(lease_peer.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed));
  EXPECT_NE(observed & ZX_EVENTPAIR_PEER_CLOSED, 0u);

  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    EXPECT_FALSE(env.vreg().enabled());
    EXPECT_FALSE(env.clock_core().enabled());
    EXPECT_FALSE(env.usb_phy().has_completer());
  });
}

TEST_F(UnmanagedTestFixture, SetConfigurationPreservesEp0AndIgnoresStaleCompletionAcrossBusReset) {
  FakeUsbDciInterface fake_dci;
  auto dalepena_val = std::make_shared<std::atomic<uint32_t>>(0);

  dut_.RunInEnvironmentTypeContext([dalepena_val](Environment& env) {
    auto& dalepena = env.reg_region()[DALEPENA::Get().addr()];
    dalepena.SetWriteCallback(
        [dalepena_val](uint64_t val_raw) { dalepena_val->store(static_cast<uint32_t>(val_raw)); });
    dalepena.SetReadCallback([dalepena_val]() -> uint64_t { return dalepena_val->load(); });
  });

  SetUpAndPowerOnDriver();

  auto cleanup_callbacks = fit::defer([&]() {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      env.reg_region()[DALEPENA::Get().addr()].SetWriteCallback([](uint64_t) {});
      env.reg_region()[DALEPENA::Get().addr()].SetReadCallback([]() -> uint64_t { return 0; });
    });
  });

  auto binding = BindDciInterface(&fake_dci);

  uint64_t gen_before = 0;
  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::EnableEp0(drv);
    Dwc3TestHelper::SetEp0CurSpeed(drv, fdescriptor::wire::UsbSpeed::kSuper);
    Dwc3TestHelper::SetControllerStarted(drv, true);
    Dwc3TestHelper::Ep0QueueSetup(drv);
    Dwc3TestHelper::SetEp0State(drv, Dwc3TestHelper::State::Setup);

    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 1));
    EXPECT_EQ(dalepena_val->load() & 0x3u, 0x3u);
    EXPECT_EQ(Dwc3TestHelper::GetEp0CurSpeed(drv), fdescriptor::wire::UsbSpeed::kSuper);
    gen_before = Dwc3TestHelper::GetEp0SetupGeneration(drv);
  });

  // Defer the DCI Control reply to hold the transfer in-flight.
  libsync::Completion control_deferred;
  dut_.RunInDriverContext([&](Dwc3& drv) { fake_dci.SetDeferControl(true, &control_deferred); });

  // Send USB_REQ_SET_CONFIGURATION.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto setup = MakeSetupPacket(
        kStandardDeviceOut, fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration), 1,
        0, 0);
    Dwc3TestHelper::SimulateSetupReceived(drv, setup);
  });

  control_deferred.Wait();
  dut_.RunInDriverContext([&](Dwc3& drv) { ASSERT_TRUE(fake_dci.has_deferred_control()); });

  // Verify that USB_REQ_SET_CONFIGURATION called ResetConfiguration() which resets user
  // endpoints without calling Ep0Reset(): EP0 OUT/IN remain enabled in software,
  // DALEPENA bits 0 and 1 remain set, and cur_speed is preserved.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_TRUE(Dwc3TestHelper::IsEpEnabled(drv, 1));
    EXPECT_EQ(dalepena_val->load() & 0x3u, 0x3u);
    EXPECT_EQ(Dwc3TestHelper::GetEp0CurSpeed(drv), fdescriptor::wire::UsbSpeed::kSuper);
  });

  // Simulate a bus reset arriving while Control(SET_CONFIGURATION) is still pending.
  dut_.RunInDriverContext([&](Dwc3& drv) { Dwc3TestHelper::HandleResetEvent(drv); });
  dut_.runtime().RunUntilIdle();

  // Reset puts the device in kDefault state and increments setup_generation.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    EXPECT_EQ(Dwc3TestHelper::GetDeviceState(drv),
              fuchsia_hardware_usb_policy::wire::DeviceState::kDefault);
    EXPECT_GT(Dwc3TestHelper::GetEp0SetupGeneration(drv), gen_before);
  });

  // Now complete the stale deferred Control() call from before the reset.
  dut_.RunInDriverContext([&](Dwc3& drv) { fake_dci.CompleteDeferredControl(ZX_OK); });
  dut_.runtime().RunUntilIdle();

  // The stale completion must be ignored and must not transition device state to kConfigured.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    EXPECT_EQ(Dwc3TestHelper::GetDeviceState(drv),
              fuchsia_hardware_usb_policy::wire::DeviceState::kDefault);
  });

  if (binding.has_value()) {
    binding->Unbind();
    dut_.runtime().RunUntilIdle();
  }

  TearDownAndPowerOffDriver();
}

TEST_F(UnmanagedTestFixture, Ep0QueueSetupIncrementsGenerationAndDropsStaleControlCompletion) {
  FakeUsbDciInterface fake_dci;
  SetUpAndPowerOnDriver();

  auto binding = BindDciInterface(&fake_dci);

  uint64_t gen_before = 0;
  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::EnableEp0(drv);
    Dwc3TestHelper::SetControllerStarted(drv, true);
    Dwc3TestHelper::Ep0QueueSetup(drv);
    Dwc3TestHelper::SetEp0State(drv, Dwc3TestHelper::State::Setup);
    gen_before = Dwc3TestHelper::GetEp0SetupGeneration(drv);
  });

  // Defer the DCI Control reply to hold the transfer in-flight.
  libsync::Completion control_deferred;
  dut_.RunInDriverContext([&](Dwc3& drv) { fake_dci.SetDeferControl(true, &control_deferred); });

  // Send USB_REQ_SET_CONFIGURATION.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto setup = MakeSetupPacket(
        kStandardDeviceOut, fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration), 1,
        0, 0);
    Dwc3TestHelper::SimulateSetupReceived(drv, setup);
  });

  control_deferred.Wait();
  dut_.RunInDriverContext([&](Dwc3& drv) { ASSERT_TRUE(fake_dci.has_deferred_control()); });

  // Simulate a new SETUP packet arriving, re-invoking Ep0QueueSetup on early abort.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::Ep0QueueSetup(drv);
    EXPECT_GT(Dwc3TestHelper::GetEp0SetupGeneration(drv), gen_before);
  });

  // Complete the stale deferred Control() call from the prior generation.
  dut_.RunInDriverContext([&](Dwc3& drv) { fake_dci.CompleteDeferredControl(ZX_OK); });
  dut_.runtime().RunUntilIdle();

  // The stale completion must be dropped and must not transition device state to kConfigured.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    EXPECT_NE(Dwc3TestHelper::GetDeviceState(drv),
              fuchsia_hardware_usb_policy::wire::DeviceState::kConfigured);
  });

  if (binding.has_value()) {
    binding->Unbind();
    dut_.runtime().RunUntilIdle();
  }

  TearDownAndPowerOffDriver();
}

namespace {

class ControlDisconnectCancellationTest : public UnmanagedTestFixture {
 public:
  void SetUp() override {
    UnmanagedTestFixture::SetUp();
    SetUpAndPowerOnDriver();
    driver_started_ = true;
    WaitForPhyReportCount(/*connected=*/true, 1u);

    dut_.RunInEnvironmentTypeContext([this](Environment& env) {
      env.reg_region()[DEPCMD::Get(0).addr()].SetWriteCallback([this](uint64_t val_raw) {
        const uint32_t cmd_type = DEPCMD::Get(0).FromValue(static_cast<uint32_t>(val_raw)).CMDTYP();
        if (cmd_type == DEPCMD::DEPSSTALL) {
          ep0_stall_count_.fetch_add(1);
        } else if (cmd_type == DEPCMD::DEPSTRTXFER) {
          ep0_out_start_xfer_count_.fetch_add(1);
        }
        if (on_ep0_out_depcmd_) {
          on_ep0_out_depcmd_(cmd_type);
        }
      });
      env.reg_region()[DEPCMD::Get(1).addr()].SetWriteCallback([this](uint64_t val_raw) {
        const uint32_t cmd_type = DEPCMD::Get(1).FromValue(static_cast<uint32_t>(val_raw)).CMDTYP();
        if (cmd_type == DEPCMD::DEPSSTALL) {
          ep0_stall_count_.fetch_add(1);
          ADD_FAILURE() << "DEPSSTALL must target physical EP0 OUT (DEPCMD 0), never EP0 IN";
        } else if (cmd_type == DEPCMD::DEPSTRTXFER) {
          ep0_in_start_xfer_count_.fetch_add(1);
        }
      });
    });

    dci_ = ConnectController();
    ASSERT_TRUE(dci_->StartController().is_ok());

    fake_dci_.SetSetConnectedCallback([this](bool connected) {
      if (connected) {
        set_connected_true_received_.Signal();
      } else {
        set_connected_false_received_.Signal();
      }
    });

    dut_.RunInDriverContext([this](Dwc3& drv) {
      Dwc3TestHelper::HandleEpTransferStartedEvent(drv, 0, 1);
      auto [client_end, server_end] =
          fidl::Endpoints<fuchsia_hardware_usb_dci::UsbDciInterface>::Create();
      dci_client_channel_ = client_end.channel().borrow();
      dci_server_channel_ = server_end.channel().borrow();
      binding_ = fidl::BindServer(
          fdf::Dispatcher::GetCurrent()->async_dispatcher(), std::move(server_end), &fake_dci_,
          [this](FakeUsbDciInterface*, fidl::UnbindInfo,
                 fidl::ServerEnd<fuchsia_hardware_usb_dci::UsbDciInterface>) {
            server_unbound_.Signal();
          });
      Dwc3TestHelper::BindDciInterface(drv, std::move(client_end), &dci_client_event_handler_);
    });
  }

  void TearDown() override {
    if (driver_started_) {
      dut_.RunInDriverContext([this](Dwc3&) {
        on_ep0_out_depcmd_ = nullptr;
        if (!HasFatalFailure()) {
          EXPECT_FALSE(fake_dci_.has_deferred_set_connected());
          EXPECT_FALSE(fake_dci_.has_deferred_control());
        }
        ResetFakeDciState();
      });

      if (binding_.has_value()) {
        dut_.RunInDriverContext([this](Dwc3&) { binding_->Unbind(); });
        server_unbound_.Wait();
        client_error_observed_.Wait();
        binding_.reset();
      }

      dci_server_channel_ = {};
      dci_client_channel_ = {};
      dci_ = {};

      TearDownAndPowerOffDriver();
      driver_started_ = false;
    }

    UnmanagedTestFixture::TearDown();
  }

 protected:
  class DciClientEventHandler
      : public fidl::WireAsyncEventHandler<fuchsia_hardware_usb_dci::UsbDciInterface> {
   public:
    explicit DciClientEventHandler(libsync::Completion* error_observed)
        : error_observed_(error_observed) {}

    void on_fidl_error(fidl::UnbindInfo) override { error_observed_->Signal(); }
    void handle_unknown_event(
        fidl::UnknownEventMetadata<fuchsia_hardware_usb_dci::UsbDciInterface>) override {}

   private:
    libsync::Completion* error_observed_;
  };

  static fdescriptor::wire::UsbSetup MakeSetConfigurationSetup(uint16_t config = 1) {
    return MakeSetupPacket(kStandardDeviceOut,
                           fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration),
                           config, 0, 0);
  }

  size_t GetPhyReportCount(bool connected) {
    size_t count = 0;
    dut_.RunInEnvironmentTypeContext([&count, connected](Environment& env) {
      count = connected ? env.usb_phy().connected_reports() : env.usb_phy().disconnected_reports();
    });
    return count;
  }

  void WaitForPhyReportCount(bool connected, size_t expected) {
    dut_.runtime().RunUntil(
        [this, connected, expected] { return GetPhyReportCount(connected) == expected; });
  }

  // Waits until Dwc3::dci_intf_ has read and dispatched every message currently queued in its
  // Zircon channel on the synchronized driver dispatcher.
  void WaitUntilDciClientDrained() {
    ASSERT_TRUE(dci_client_channel_->is_valid());
    dut_.runtime().RunUntil([this] {
      return dut_.RunInDriverContext<bool>([this](Dwc3&) {
        zx_signals_t observed = 0;
        return dci_client_channel_->wait_one(ZX_CHANNEL_READABLE, zx::time::infinite_past(),
                                             &observed) == ZX_ERR_TIMED_OUT;
      });
    });
  }

  void DispatchDeferredControl(const fdescriptor::wire::UsbSetup& setup) {
    const size_t prev_connected_reports = GetPhyReportCount(/*connected=*/true);
    const bool is_set_configuration =
        setup.bm_request_type == kStandardDeviceOut &&
        setup.b_request == fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration);
    control_deferred_.Reset();
    dut_.RunInDriverContext([this, &setup](Dwc3& drv) {
      fake_dci_.SetDeferControl(true, &control_deferred_);
      Dwc3TestHelper::SimulateSetupReceived(drv, setup);
    });
    control_deferred_.Wait();
    dut_.RunInDriverContext([this](Dwc3&) {
      ASSERT_TRUE(fake_dci_.has_deferred_control());
      fake_dci_.SetDeferControl(false, nullptr);
    });
    WaitUntilDciClientDrained();
    if (is_set_configuration) {
      WaitForPhyReportCount(/*connected=*/true, prev_connected_reports + 1);
    }
  }

  void ResetFakeDciState() {
    fake_dci_.SetDeferControl(false, nullptr);
    fake_dci_.SetDeferSetConnectedFalse(false);
    fake_dci_.SetControlCallback(nullptr);
    fake_dci_.SetSetConnectedCallback(nullptr);
    fake_dci_.ResetDeferredCompleters();
  }

  void WaitForDisconnectDrain(size_t prev_disconnected_reports) {
    dut_.runtime().RunUntil([this] {
      return dut_.RunInDriverContext<bool>(
          [](Dwc3& drv) { return !Dwc3TestHelper::GetPowerOn(drv); });
    });
    WaitForPhy();
    WaitForPhyReportCount(/*connected=*/false, prev_disconnected_reports + 1);
    WaitUntilDciClientDrained();
  }

  void CompleteDisconnectDrain() {
    const size_t prev_disconnected_reports = GetPhyReportCount(/*connected=*/false);
    dut_.RunInDriverContext([this](Dwc3&) { fake_dci_.CompleteDeferredSetConnected(ZX_OK); });
    WaitForDisconnectDrain(prev_disconnected_reports);
  }

  void TriggerUnplugAndDrain() {
    const size_t prev_disconnected_reports = GetPhyReportCount(/*connected=*/false);
    set_connected_false_received_.Reset();
    dut_.RunInDriverContext([this](Dwc3&) { fake_dci_.SetDeferSetConnectedFalse(false); });
    dut_.RunInEnvironmentTypeContext(
        [](Environment& env) { env.usb_phy().TriggerConnection(false); });
    set_connected_false_received_.Wait();
    WaitForDisconnectDrain(prev_disconnected_reports);
  }

  void TriggerReplug() {
    const size_t prev_connected_reports = GetPhyReportCount(/*connected=*/true);
    set_connected_true_received_.Reset();
    dut_.RunInEnvironmentTypeContext(
        [](Environment& env) { env.usb_phy().TriggerConnection(true); });
    set_connected_true_received_.Wait();
    dut_.runtime().RunUntil([this] {
      return dut_.RunInDriverContext<bool>(
          [](Dwc3& drv) { return Dwc3TestHelper::GetPowerOn(drv); });
    });
    WaitForPhy();
    WaitForPhyReportCount(/*connected=*/true, prev_connected_reports + 1);
    WaitUntilDciClientDrained();
    dut_.RunInDriverContext(
        [](Dwc3& drv) { Dwc3TestHelper::HandleEpTransferStartedEvent(drv, 0, 1); });
  }

  void TriggerLiveBusReset() {
    set_connected_false_received_.Reset();
    dut_.RunInDriverContext([this](Dwc3& drv) {
      fake_dci_.SetDeferSetConnectedFalse(false);
      Dwc3TestHelper::HandleResetEvent(drv);
      Dwc3TestHelper::HandleEpTransferStartedEvent(drv, 0, 1);
    });
    set_connected_false_received_.Wait();
    WaitUntilDciClientDrained();
  }

  void SimulateDciPeerCloseWithDeferredControl() {
    ASSERT_TRUE(binding_.has_value());
    dut_.RunInDriverContext([this](Dwc3&) {
      fake_dci_.DropDeferredControl();
      binding_->Unbind();
    });
    server_unbound_.Wait();
    client_error_observed_.Wait();
    dci_server_channel_ = {};
    dci_client_channel_ = {};
    binding_.reset();
  }

  void StopDriverWithInFlightControl() {
    ASSERT_TRUE(driver_started_);
    dut_.RunInDriverContext([this](Dwc3&) { on_ep0_out_depcmd_ = nullptr; });
    dci_client_channel_ = {};
    dci_ = {};
    TearDownAndPowerOffDriver();
    if (binding_.has_value()) {
      server_unbound_.Wait();
      binding_.reset();
    }
    dci_server_channel_ = {};
    ResetFakeDciState();
    driver_started_ = false;
  }

  inspect::Hierarchy ReadDriverInspect() {
    inspect::Hierarchy hierarchy;
    dut_.RunInDriverContext([&hierarchy](Dwc3& drv) {
      hierarchy =
          fpromise::run_single_threaded(inspect::ReadFromInspector(drv.inspector().inspector()))
              .take_value();
    });
    return hierarchy;
  }

  static std::vector<std::string> ExtractInspectEvents(const inspect::Hierarchy& metrics_root) {
    std::vector<std::string> events;
    // Dwc3Metrics::RecordMetrics() omits "event_history" when no events exist.
    const auto* history = metrics_root.GetByPath({"event_history"});
    if (history == nullptr) {
      return events;
    }
    for (const auto& child : history->children()) {
      const auto* evt = child.node().get_property<inspect::StringPropertyValue>("event");
      if (evt != nullptr) {
        events.push_back(evt->value());
      }
    }
    return events;
  }

  std::vector<std::string> ReadInspectEvents() {
    const inspect::Hierarchy hierarchy = ReadDriverInspect();
    const auto* dwc3_node = hierarchy.GetByPath({"dwc3"});
    if (dwc3_node == nullptr) {
      ADD_FAILURE() << "Missing 'dwc3' Inspect node";
      return {};
    }
    return ExtractInspectEvents(*dwc3_node);
  }

  std::vector<std::string> ReadMetricsInspectEvents() {
    std::optional<inspect::Hierarchy> hierarchy;
    dut_.RunInDriverContext([&hierarchy](Dwc3& drv) {
      inspect::Inspector inspector = Dwc3TestHelper::RecordMetrics(drv);
      auto result = inspect::ReadFromVmo(inspector.DuplicateVmo());
      if (result.is_ok()) {
        hierarchy = result.take_value();
      }
    });
    if (!hierarchy.has_value()) {
      ADD_FAILURE() << "Failed to read metrics Inspect VMO";
      return {};
    }
    return ExtractInspectEvents(*hierarchy);
  }

  bool HasInspectEventContaining(std::string_view needle, bool driver_stopped = false) {
    const std::vector<std::string> events =
        driver_stopped ? ReadMetricsInspectEvents() : ReadInspectEvents();
    return std::ranges::any_of(events,
                               [needle](const std::string& evt) { return evt.contains(needle); });
  }

  void ResetEp0Counters() {
    ep0_stall_count_.store(0);
    ep0_out_start_xfer_count_.store(0);
    ep0_in_start_xfer_count_.store(0);
  }

  void ExpectNoEp0Activity(bool driver_stopped = false) {
    EXPECT_EQ(ep0_stall_count_.load(), 0u);
    EXPECT_EQ(ep0_out_start_xfer_count_.load(), 0u);
    EXPECT_EQ(ep0_in_start_xfer_count_.load(), 0u);
    EXPECT_FALSE(HasInspectEventContaining("ep0: Stalled setup request", driver_stopped));
  }

  void CompleteDeferredControlAndExpectNoActivity(zx_status_t status, const char* context) {
    SCOPED_TRACE(context);
    ResetEp0Counters();
    dut_.RunInDriverContext([this, status](Dwc3&) { fake_dci_.CompleteDeferredControl(status); });
    WaitUntilDciClientDrained();
    ExpectNoEp0Activity();
  }

  void VerifyLiveGetDescriptorRecovery() {
    constexpr size_t kDescriptorLen = 18;
    const std::vector<uint8_t> kExpectedDescriptor(kDescriptorLen, 0xab);
    ResetEp0Counters();

    dut_.RunInDriverContext([this, &kExpectedDescriptor](Dwc3& drv) {
      fake_dci_.SetDeferControl(false, nullptr);
      fake_dci_.SetControlStatus(ZX_OK);
      fake_dci_.SetReadData(kExpectedDescriptor);
      Dwc3TestHelper::SimulateSetupReceived(drv, MakeGetDescriptorSetup(kDescriptorLen));
    });

    dut_.runtime().RunUntil([this] { return ep0_in_start_xfer_count_.load() == 1u; });
    EXPECT_EQ(ep0_stall_count_.load(), 0u);
    EXPECT_EQ(ep0_out_start_xfer_count_.load(), 0u);

    std::vector<uint8_t> dma_payload(kDescriptorLen, 0);
    dut_.RunInDriverContext([&dma_payload](Dwc3& drv) {
      dwc3_trb_t* trb = Dwc3TestHelper::GetCurrentReadTrb(drv);
      ASSERT_NE(trb, nullptr);
      EXPECT_EQ(TRB_TRBCTL(trb->control), static_cast<uint32_t>(TRB_TRBCTL_CONTROL_DATA));
      Dwc3TestHelper::ReadEp0Buffer(drv, dma_payload.data(), 0, dma_payload.size());

      Dwc3TestHelper::HandleEpTransferStartedEvent(drv, 1, 1);
      Dwc3TestHelper::SimulateDataInPhase(drv);
      Dwc3TestHelper::SimulateStatusPhase(drv, /*is_in=*/false);
      Dwc3TestHelper::HandleEpTransferStartedEvent(drv, 0, 1);
    });
    EXPECT_EQ(dma_payload, kExpectedDescriptor);
  }

  const zx::unowned_channel& dci_server_channel() const { return dci_server_channel_; }
  // Must be called on the driver dispatcher (inside dut_.RunInDriverContext).
  void SetEp0OutDepcmdObserver(fit::function<void(uint32_t)> observer) {
    on_ep0_out_depcmd_ = std::move(observer);
  }

  // Declared before `fake_dci_` and `binding_` so completion and handler pointers outlive all
  // FIDL bindings across normal teardown and early ASSERT_* returns.
  libsync::Completion server_unbound_;
  libsync::Completion client_error_observed_;
  libsync::Completion control_deferred_;
  libsync::Completion set_connected_true_received_;
  libsync::Completion set_connected_false_received_;
  DciClientEventHandler dci_client_event_handler_{&client_error_observed_};
  std::atomic<uint32_t> ep0_stall_count_{0};
  std::atomic<uint32_t> ep0_out_start_xfer_count_{0};
  std::atomic<uint32_t> ep0_in_start_xfer_count_{0};

  FakeUsbDciInterface fake_dci_;
  std::optional<fidl::ServerBindingRef<fuchsia_hardware_usb_dci::UsbDciInterface>> binding_;
  zx::unowned_channel dci_client_channel_;
  fidl::SyncClient<fuchsia_hardware_usb_dci::UsbDci> dci_;
  bool driver_started_{false};

 private:
  zx::unowned_channel dci_server_channel_;
  fit::function<void(uint32_t)> on_ep0_out_depcmd_;
};

TEST_F(ControlDisconnectCancellationTest, StaleControlAfterDisconnectAndBusResetIsIgnoredCleanly) {
  // 1. In-flight Control() canceled with ZX_ERR_CANCELED while SetConnected(false) drain is open.
  set_connected_false_received_.Reset();
  dut_.RunInDriverContext([this](Dwc3&) { fake_dci_.SetDeferSetConnectedFalse(true); });
  DispatchDeferredControl(MakeSetConfigurationSetup());

  dut_.RunInEnvironmentTypeContext(
      [](Environment& env) { env.usb_phy().TriggerConnection(false); });
  set_connected_false_received_.Wait();

  dut_.RunInDriverContext([this](Dwc3&) { ASSERT_TRUE(fake_dci_.has_deferred_set_connected()); });
  {
    const inspect::Hierarchy drain_hierarchy = ReadDriverInspect();
    const auto* dwc3_node = drain_hierarchy.GetByPath({"dwc3"});
    ASSERT_NE(dwc3_node, nullptr);
    const auto* hw_state =
        dwc3_node->node().get_property<inspect::StringPropertyValue>("hardware_state");
    ASSERT_NE(hw_state, nullptr);
    EXPECT_EQ(hw_state->value(), "inactive");
  }

  CompleteDeferredControlAndExpectNoActivity(ZX_ERR_CANCELED, "drain open");
  EXPECT_FALSE(HasInspectEventContaining("ep0: Aborted status stage"));

  CompleteDisconnectDrain();
  TriggerReplug();

  // 2. Synchronous ZX_OK GET_DESCRIPTOR reply arriving after unplug, drain, and replug: ignored
  // without starting a stale Control-Read data stage or stalling EP0.
  dut_.RunInDriverContext([this](Dwc3&) { fake_dci_.SetReadData(std::vector<uint8_t>(18, 0x5a)); });
  DispatchDeferredControl(MakeGetDescriptorSetup(18));

  TriggerUnplugAndDrain();
  TriggerReplug();

  CompleteDeferredControlAndExpectNoActivity(ZX_OK, "GET_DESCRIPTOR after replug");
  VerifyLiveGetDescriptorRecovery();

  // 3. Stale ZX_ERR_INTERNAL after unplug/replug is also ignored cleanly at debug level.
  DispatchDeferredControl(MakeSetConfigurationSetup());
  TriggerUnplugAndDrain();
  TriggerReplug();

  CompleteDeferredControlAndExpectNoActivity(ZX_ERR_INTERNAL, "ZX_ERR_INTERNAL after replug");

  // 4. Live-link DEVT_USB_RESET ignores stale Control() cleanly and recovers.
  DispatchDeferredControl(MakeSetConfigurationSetup());
  TriggerLiveBusReset();

  CompleteDeferredControlAndExpectNoActivity(ZX_ERR_CANCELED, "live-link bus reset");
  VerifyLiveGetDescriptorRecovery();

  // 5. Hardware DEVT_DISCONNECT event (HandleDisconnectedEvent) ignores stale Control() cleanly.
  DispatchDeferredControl(MakeSetConfigurationSetup());
  set_connected_false_received_.Reset();
  dut_.RunInDriverContext([this](Dwc3& drv) {
    fake_dci_.SetDeferSetConnectedFalse(false);
    Dwc3TestHelper::HandleDisconnectedEvent(drv);
  });
  set_connected_false_received_.Wait();
  WaitUntilDciClientDrained();

  CompleteDeferredControlAndExpectNoActivity(ZX_ERR_IO_NOT_PRESENT, "DEVT_DISCONNECT");
}

TEST_F(ControlDisconnectCancellationTest, TransportPeerCloseAfterDisconnectIsIgnoredCleanly) {
  DispatchDeferredControl(MakeSetConfigurationSetup());
  TriggerUnplugAndDrain();
  TriggerReplug();

  ResetEp0Counters();
  SimulateDciPeerCloseWithDeferredControl();

  ExpectNoEp0Activity();
  EXPECT_FALSE(HasInspectEventContaining("ep0: Aborted status stage"));
}

TEST_F(ControlDisconnectCancellationTest, ControllerStopAndDriverStopIgnoreInFlightControlCleanly) {
  // 1. Reply arriving while controller_started_ is false (after StopController).
  DispatchDeferredControl(MakeSetConfigurationSetup());
  ASSERT_TRUE(dci_->StopController().is_ok());

  CompleteDeferredControlAndExpectNoActivity(ZX_ERR_INTERNAL, "while controller stopped");

  ASSERT_TRUE(dci_->StartController().is_ok());
  dut_.RunInDriverContext(
      [](Dwc3& drv) { Dwc3TestHelper::HandleEpTransferStartedEvent(drv, 0, 1); });

  // 2. Reply arriving after StopController() + StartController() restart.
  DispatchDeferredControl(MakeSetConfigurationSetup());
  ASSERT_TRUE(dci_->StopController().is_ok());
  ASSERT_TRUE(dci_->StartController().is_ok());
  dut_.RunInDriverContext(
      [](Dwc3& drv) { Dwc3TestHelper::HandleEpTransferStartedEvent(drv, 0, 1); });

  CompleteDeferredControlAndExpectNoActivity(ZX_ERR_CANCELED, "after Stop/StartController");
  VerifyLiveGetDescriptorRecovery();

  // 3. Driver Stop() while Control() is still in flight on dci_intf_.
  DispatchDeferredControl(MakeSetConfigurationSetup());
  ResetEp0Counters();
  StopDriverWithInFlightControl();
  ExpectNoEp0Activity(/*driver_stopped=*/true);
}

TEST_F(ControlDisconnectCancellationTest, Ep0StartStatusInRejectsOutstandingControl) {
  DispatchDeferredControl(MakeSetConfigurationSetup(1));

  ResetEp0Counters();
  dut_.RunInDriverContext([](Dwc3& drv) {
    Dwc3TestHelper::SetEp0State(drv, Dwc3TestHelper::State::WaitHost);
    Dwc3TestHelper::HandleEp0TransferNotReadyEvent(drv, 1, DEPEVT_XFER_NOT_READY_STAGE_STATUS);

    EXPECT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::Setup);
    EXPECT_TRUE(Dwc3TestHelper::IsEp0OutStalled(drv));
    dwc3_trb_t* trb = Dwc3TestHelper::GetCurrentReadTrb(drv);
    ASSERT_NE(trb, nullptr);
    EXPECT_EQ(TRB_TRBCTL(trb->control), static_cast<uint32_t>(TRB_TRBCTL_SETUP));
    EXPECT_NE(trb->control & TRB_HWO, 0u);
    Dwc3TestHelper::HandleEpTransferStartedEvent(drv, 0, 1);
  });

  EXPECT_EQ(ep0_in_start_xfer_count_.load(), 0u);
  EXPECT_EQ(ep0_stall_count_.load(), 1u);
  EXPECT_EQ(ep0_out_start_xfer_count_.load(), 1u);
  EXPECT_TRUE(HasInspectEventContaining(
      "ep0: Aborted status stage with Control([type=0x00 req=0x09 val=0x0001 idx=0x0000 len=0]) "
      "still in flight (ep=1, state=WaitHost)"));

  // Late Control() reply from the aborted transfer is ignored cleanly without stalling or
  // starting a Status stage.
  CompleteDeferredControlAndExpectNoActivity(ZX_OK, "late reply after status abort");
  dut_.RunInDriverContext(
      [](Dwc3& drv) { EXPECT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::Setup); });

  VerifyLiveGetDescriptorRecovery();
}

TEST_F(ControlDisconnectCancellationTest, StaleControlCompletionPreservesNewInFlightGuard) {
  // Dispatch generation N Control(), then supersede it with a bus reset and generation N+1
  // Control() while generation N is still queued in fake_dci_.
  DispatchDeferredControl(MakeSetConfigurationSetup(1));
  TriggerLiveBusReset();
  DispatchDeferredControl(MakeSetConfigurationSetup(2));

  // Complete the stale generation N reply first; it must not clear ep0_.control_in_flight for
  // generation N+1.
  CompleteDeferredControlAndExpectNoActivity(ZX_OK, "stale generation N reply");
  dut_.RunInDriverContext([](Dwc3& drv) {
    EXPECT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::TwoStage);
  });

  // Entering Ep0StartStatusIn while generation N+1 Control() is still outstanding must still catch
  // the in-flight call, stall EP0, and re-arm Setup.
  ResetEp0Counters();
  dut_.RunInDriverContext([](Dwc3& drv) {
    Dwc3TestHelper::SetEp0State(drv, Dwc3TestHelper::State::WaitHost);
    Dwc3TestHelper::HandleEp0TransferNotReadyEvent(drv, 1, DEPEVT_XFER_NOT_READY_STAGE_STATUS);

    EXPECT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::Setup);
    EXPECT_TRUE(Dwc3TestHelper::IsEp0OutStalled(drv));
    Dwc3TestHelper::HandleEpTransferStartedEvent(drv, 0, 1);
  });
  EXPECT_EQ(ep0_in_start_xfer_count_.load(), 0u);
  EXPECT_EQ(ep0_stall_count_.load(), 1u);
  EXPECT_EQ(ep0_out_start_xfer_count_.load(), 1u);
  EXPECT_TRUE(HasInspectEventContaining("ep0: Aborted status stage with Control"));

  // Drain the now-stale generation N+1 reply and verify subsequent enumeration recovers cleanly.
  CompleteDeferredControlAndExpectNoActivity(ZX_OK, "stale generation N+1 reply");

  VerifyLiveGetDescriptorRecovery();
}

TEST_F(ControlDisconnectCancellationTest, HandleDisconnectedEventResetsEp0BeforeSetConnectedFalse) {
  DispatchDeferredControl(MakeSetConfigurationSetup());

  // Verify the server channel has no unread message before triggering HandleDisconnectedEvent().
  dut_.RunInDriverContext([this](Dwc3&) {
    ASSERT_TRUE(dci_server_channel()->is_valid());
    zx_signals_t observed = 0;
    ASSERT_EQ(
        dci_server_channel()->wait_one(ZX_CHANNEL_READABLE, zx::time::infinite_past(), &observed),
        ZX_ERR_TIMED_OUT);
  });

  ResetEp0Counters();
  set_connected_false_received_.Reset();
  dut_.RunInDriverContext([this](Dwc3& drv) {
    fake_dci_.SetDeferSetConnectedFalse(false);
    {
      auto clear_observer = fit::defer([this] { SetEp0OutDepcmdObserver(nullptr); });
      SetEp0OutDepcmdObserver([this](uint32_t cmd_type) {
        zx_signals_t observed = 0;
        EXPECT_EQ(dci_server_channel()->wait_one(ZX_CHANNEL_READABLE, zx::time::infinite_past(),
                                                 &observed),
                  ZX_ERR_TIMED_OUT)
            << "SetConnected(false) must not be queued on dci_intf_ before "
               "ResetEndpointsForBusTransition() writes DEPCMD(0) (cmd_type="
            << cmd_type << ")";
      });
      Dwc3TestHelper::HandleDisconnectedEvent(drv);
    }
    Dwc3TestHelper::HandleEpTransferStartedEvent(drv, 0, 1);
  });

  EXPECT_EQ(ep0_out_start_xfer_count_.load(), 1u);
  set_connected_false_received_.Wait();
  WaitUntilDciClientDrained();

  CompleteDeferredControlAndExpectNoActivity(ZX_ERR_IO_NOT_PRESENT,
                                             "stale Control after HandleDisconnectedEvent");
  VerifyLiveGetDescriptorRecovery();
}

}  // namespace

TEST_F(UnmanagedTestFixture, StartPeripheralModeRestoresCoreRegistersAfterExternalReset) {
  ver_number_ = 0x5533310a;

  auto gsbuscfg0_val = std::make_shared<std::atomic<uint32_t>>(0);
  auto guctl2_val = std::make_shared<std::atomic<uint32_t>>(0);
  auto gfladj_val = std::make_shared<std::atomic<uint32_t>>(0);

  auto cleanup_callbacks = fit::defer([&]() {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      env.reg_region()[GSBUSCFG0::Get().addr()].SetReadCallback([]() -> uint64_t { return 0; });
      env.reg_region()[GSBUSCFG0::Get().addr()].SetWriteCallback([](uint64_t) {});
      env.reg_region()[GUCTL2::Get().addr()].SetWriteCallback([](uint64_t) {});
      env.reg_region()[GFLADJ::Get().addr()].SetWriteCallback([](uint64_t) {});
    });
  });

  dut_.RunInEnvironmentTypeContext([gsbuscfg0_val, guctl2_val, gfladj_val](Environment& env) {
    env.SetFrameLengthAdjustment(0xa0, /*refclk_lpm_sel=*/true);
    env.reg_region()[GSBUSCFG0::Get().addr()].SetReadCallback(
        []() -> uint64_t { return 0xabcd00ffu; });
    env.reg_region()[GSBUSCFG0::Get().addr()].SetWriteCallback(
        [gsbuscfg0_val](uint64_t val) { gsbuscfg0_val->store(static_cast<uint32_t>(val)); });
    env.reg_region()[GUCTL2::Get().addr()].SetWriteCallback(
        [guctl2_val](uint64_t val) { guctl2_val->store(static_cast<uint32_t>(val)); });
    env.reg_region()[GFLADJ::Get().addr()].SetWriteCallback(
        [gfladj_val](uint64_t val) { gfladj_val->store(static_cast<uint32_t>(val)); });
  });

  SetUpAndPowerOnDriver();

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_TRUE(dci_service.is_ok());
  fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};

  // Clear captured register values right before StartController() to simulate an external PHY/core
  // reset occurring between ResetHw() and StartPeripheralMode().
  gsbuscfg0_val->store(0);
  guctl2_val->store(0);
  gfladj_val->store(0);

  auto start_res = dci->StartController();
  ASSERT_TRUE(start_res.ok());
  ASSERT_TRUE(start_res.value().is_ok());

  EXPECT_EQ(gsbuscfg0_val->load(), 0xabcd0002u);
  EXPECT_EQ(GUCTL2::Get().FromValue(guctl2_val->load()).Rst_actbitlater(), 0u);
  auto gfladj = GFLADJ::Get().FromValue(gfladj_val->load());
  EXPECT_EQ(gfladj.GFLADJ_30MHZ(), 0x20u);
  EXPECT_EQ(gfladj.GFLADJ_30MHZ_SDBND_SEL(), 1u);
  EXPECT_EQ(gfladj.GFLADJ_REFCLK_LPM_SEL(), 1u);

  TearDownAndPowerOffDriver();
}

TEST_F(UnmanagedTestFixture, ResetHwRestoresPrtcapdirDevice) {
  auto gctl_val = std::make_shared<std::atomic<uint32_t>>(0);

  auto cleanup_callbacks = fit::defer([&]() {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      env.reg_region()[GCTL::Get().addr()].SetReadCallback([]() -> uint64_t { return 0; });
      env.reg_region()[GCTL::Get().addr()].SetWriteCallback([](uint64_t) {});
    });
  });

  dut_.RunInEnvironmentTypeContext([gctl_val](Environment& env) {
    // Simulate register state where GCTL.PRTCAPDIR is 0 (hardware default after CSFTRST).
    auto& gctl_reg = env.reg_region()[GCTL::Get().addr()];
    gctl_reg.SetReadCallback([gctl_val]() -> uint64_t { return gctl_val->load(); });
    gctl_reg.SetWriteCallback(
        [gctl_val](uint64_t val) { gctl_val->store(static_cast<uint32_t>(val)); });
    gctl_val->store(GCTL::Get().FromValue(0).reg_value());
  });

  zx::result start = dut_.StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
    dwc3_config::Config cfg;
    cfg.enable_suspend() = false;
    cfg.bypass_platform_extension() = true;
    args.config(cfg.ToVmo());
  });
  ASSERT_TRUE(start.is_ok());
  WaitForPhy();

  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    auto gctl =
        GCTL::Get().FromValue(static_cast<uint32_t>(env.reg_region()[GCTL::Get().addr()].Read()));
    EXPECT_EQ(gctl.PRTCAPDIR(), GCTL::PRTCAPDIR_DEVICE);
  });

  EXPECT_EQ(ZX_OK, dut_.StopDriver().status_value());
}

TEST_F(UnmanagedTestFixture, Usb2OnlyModeConfiguredFromPhyMetadata) {
  auto guctl1_val = std::make_shared<std::atomic<uint32_t>>(0);
  auto dcfg_val = std::make_shared<std::atomic<uint32_t>>(0);

  dut_.RunInEnvironmentTypeContext([guctl1_val, dcfg_val](Environment& env) {
    fphy::Metadata metadata;
    std::vector<fphy::UsbPhyMode> modes;
    modes.push_back(fphy::UsbPhyMode{{
        .protocol = fphy::ProtocolVersion::kUsb20,
        .dr_mode = fphy::Mode::kPeripheral,
        .is_otg_capable = false,
    }});
    metadata.usb_phy_modes() = std::move(modes);
    env.SetPhyMetadata(std::move(metadata));

    env.reg_region()[GUCTL1::Get().addr()].SetWriteCallback(
        [guctl1_val](uint64_t val) { guctl1_val->store(static_cast<uint32_t>(val)); });
    env.reg_region()[DCFG::Get().addr()].SetWriteCallback(
        [dcfg_val](uint64_t val) { dcfg_val->store(static_cast<uint32_t>(val)); });
  });

  zx::result start = dut_.StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
    dwc3_config::Config cfg;
    cfg.enable_suspend() = false;
    cfg.bypass_platform_extension() = true;
    args.config(cfg.ToVmo());
  });
  ASSERT_OK(start);
  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  dut_.RunInDriverContext(
      [](Dwc3& drv) { EXPECT_EQ(drv.max_speed(), fdescriptor::UsbSpeed::kHigh); });

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_OK(dci_service.status_value());
  fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};
  ASSERT_OK(dci->StartController().status());

  TriggerConnectionPlugIn(fdescriptor::UsbSpeed::kHigh);

  dut_.runtime().RunUntil([&]() {
    return dut_.RunInDriverContext<bool>(
        [](Dwc3& drv) { return Dwc3TestHelper::GetPowerOn(drv) && Dwc3TestHelper::IsActive(drv); });
  });

  EXPECT_EQ(GUCTL1::Get().FromValue(guctl1_val->load()).DEV_FORCE_20_CLK_FOR_30_CLK(), 1u);
  EXPECT_EQ(DCFG::Get().FromValue(dcfg_val->load()).DEVSPD(), DCFG::DEVSPD_HIGH);

  TearDownAndPowerOffDriver();
}

TEST_F(UnmanagedTestFixture, FailedConnectPowersDownNotifiesPhyAndRearmsWatcher) {
  ASSERT_OK(dut_.StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
                  dwc3_config::Config cfg;
                  cfg.enable_suspend() = false;
                  cfg.bypass_platform_extension() = true;
                  args.config(cfg.ToVmo());
                })
                .status_value());
  WaitForPhy();

  zx::eventpair lease_client, lease_peer;
  ASSERT_OK(zx::eventpair::create(0, &lease_client, &lease_peer));

  size_t disconnected_reports_before = 0;
  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    disconnected_reports_before = env.usb_phy().disconnected_reports();
    env.usb_phy().completion()->Reset();
  });
  EXPECT_EQ(disconnected_reports_before, 1u);

  // Force DCTL.CSFTRST to stay asserted so ResetHw() times out on connect.
  stuck_reset_test_.store(true);
  auto clear_stuck_reset = fit::defer([this]() { stuck_reset_test_.store(false); });

  dut_.RunInEnvironmentTypeContext(
      [&](Environment& env) { env.usb_phy().TriggerConnection(true, std::move(lease_client)); });
  dut_.runtime().RunUntilIdle();

  // Watcher must re-arm and PHY must receive ConnectStatusChanged(false) with core off.
  WaitForPhy();

  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    EXPECT_EQ(env.usb_phy().connected_reports(), 0u);
    EXPECT_EQ(env.usb_phy().disconnected_reports(), disconnected_reports_before + 1);
  });

  dut_.RunInDriverContext([](Dwc3& drv) {
    EXPECT_FALSE(Dwc3TestHelper::GetPowerOn(drv));
    EXPECT_FALSE(Dwc3TestHelper::HasConnectionLease(drv));
    EXPECT_EQ(Dwc3TestHelper::GetConnectFailures(drv), 1u);
  });

  zx_signals_t observed = 0;
  EXPECT_OK(lease_peer.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed));
  EXPECT_NE(observed & ZX_EVENTPAIR_PEER_CLOSED, 0u);

  stuck_reset_test_.store(false);
  EXPECT_OK(dut_.StopDriver().status_value());
}

TEST_F(UnmanagedTestFixture, WaitForPhyAwaitsCrossChannelStatusReportOnFailedConnect) {
  dut_.RunInEnvironmentTypeContext(
      [](Environment& env) { env.usb_phy().set_defer_status_reports(true); });
  auto restore_phy = fit::defer([this] {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      env.usb_phy().set_defer_status_reports(false);
      env.usb_phy().FlushDeferredStatusReports();
    });
  });

  auto wait_for_rearmed_before_report = [this] {
    dut_.runtime().RunUntil([this] {
      return dut_.RunInEnvironmentTypeContext<bool>([](Environment& env) {
        return env.usb_phy().has_completer() && env.usb_phy().has_deferred_status_reports();
      });
    });
  };

  ASSERT_OK(StartDriverWithoutPlatformExtension());

  // Force the cross-channel race order: ConnectionWatcher re-arms before FakeUsbPhy applies
  // the startup UsbPhy.ConnectStatusChanged(false) report.
  wait_for_rearmed_before_report();

  EXPECT_FALSE(WaitForPhyWithTimeout(zx::msec(0)));

  size_t disconnected_reports_before = 0;
  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    EXPECT_EQ(env.usb_phy().connected_reports(), 0u);
    EXPECT_EQ(env.usb_phy().disconnected_reports(), 0u);
    env.usb_phy().FlushDeferredStatusReports();
    disconnected_reports_before = env.usb_phy().disconnected_reports();
  });
  WaitForPhy();
  EXPECT_EQ(disconnected_reports_before, 1u);

  // Repeat the cross-channel reordering on a failed connect.
  stuck_reset_test_.store(true);
  auto clear_stuck_reset = fit::defer([this] { stuck_reset_test_.store(false); });

  zx::eventpair lease_client, lease_peer;
  ASSERT_OK(zx::eventpair::create(0, &lease_client, &lease_peer));
  dut_.RunInEnvironmentTypeContext(
      [&](Environment& env) { env.usb_phy().TriggerConnection(true, std::move(lease_client)); });

  wait_for_rearmed_before_report();

  EXPECT_FALSE(WaitForPhyWithTimeout(zx::msec(0)));

  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    EXPECT_EQ(env.usb_phy().connected_reports(), 0u);
    EXPECT_EQ(env.usb_phy().disconnected_reports(), disconnected_reports_before);
    env.usb_phy().FlushDeferredStatusReports();
  });

  WaitForPhy();
  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    EXPECT_EQ(env.usb_phy().connected_reports(), 0u);
    EXPECT_EQ(env.usb_phy().disconnected_reports(), disconnected_reports_before + 1);
  });

  zx_signals_t observed = 0;
  EXPECT_OK(lease_peer.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed));
  EXPECT_NE(observed & ZX_EVENTPAIR_PEER_CLOSED, 0u);

  stuck_reset_test_.store(false);
  EXPECT_OK(dut_.StopDriver().status_value());
}

TEST_F(UnmanagedTestFixture, StopEventsEndsOnlyStaleStartsWhilePoweredOn) {
  std::atomic<uint32_t> dalepena_val{0};
  std::vector<uint32_t> ep0_out_ended_rsrc_ids;
  std::vector<uint32_t> ep2_ended_rsrc_ids;
  std::vector<uint32_t> pending_event_batches;
  uint32_t dalepena_during_ep0_end = 0;
  uint32_t dalepena_during_ep2_end = 0;

  SetUpAndPowerOnDriver();

  auto cleanup_depcmd0 = DeferClearDepcmdCallbacks(0);
  auto cleanup_depcmd2 = DeferClearDepcmdCallbacks(2);
  auto cleanup_regs = fit::defer([this]() {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      env.reg_region()[DALEPENA::Get().addr()].SetReadCallback([]() -> uint64_t { return 0; });
      env.reg_region()[DALEPENA::Get().addr()].SetWriteCallback([](uint64_t) {});
      env.reg_region()[GEVNTCOUNT::Get(0).addr()].SetReadCallback([]() -> uint64_t { return 0; });
      env.reg_region()[GEVNTCOUNT::Get(0).addr()].SetWriteCallback([](uint64_t) {});
    });
  });

  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    env.reg_region()[DALEPENA::Get().addr()].SetReadCallback(
        [&]() -> uint64_t { return dalepena_val.load(); });
    env.reg_region()[DALEPENA::Get().addr()].SetWriteCallback(
        [&](uint64_t val) { dalepena_val.store(static_cast<uint32_t>(val)); });

    env.reg_region()[DEPCMD::Get(0).addr()].SetWriteCallback([&](uint64_t val) {
      auto cmd = DEPCMD::Get(0).FromValue(static_cast<uint32_t>(val));
      if (cmd.CMDTYP() == DEPCMD::DEPENDXFER) {
        dalepena_during_ep0_end = dalepena_val.load();
        ep0_out_ended_rsrc_ids.push_back(cmd.COMMANDPARAM());
      }
    });
    env.reg_region()[DEPCMD::Get(0).addr()].SetReadCallback([]() -> uint64_t { return 0; });

    env.reg_region()[DEPCMD::Get(2).addr()].SetWriteCallback([&](uint64_t val) {
      auto cmd = DEPCMD::Get(2).FromValue(static_cast<uint32_t>(val));
      if (cmd.CMDTYP() == DEPCMD::DEPENDXFER) {
        dalepena_during_ep2_end = dalepena_val.load();
        ep2_ended_rsrc_ids.push_back(cmd.COMMANDPARAM());
      }
    });
    env.reg_region()[DEPCMD::Get(2).addr()].SetReadCallback([]() -> uint64_t { return 0; });

    env.reg_region()[GEVNTCOUNT::Get(0).addr()].SetReadCallback([&]() -> uint64_t {
      return pending_event_batches.empty() ? 0 : pending_event_batches.front();
    });
    env.reg_region()[GEVNTCOUNT::Get(0).addr()].SetWriteCallback([&](uint64_t val) {
      if (pending_event_batches.empty()) {
        return;
      }
      const uint32_t cleared = GEVNTCOUNT::Get(0).FromValue(static_cast<uint32_t>(val)).EVNTCOUNT();
      if (cleared >= pending_event_batches.front()) {
        pending_event_batches.erase(pending_event_batches.begin());
      } else {
        pending_event_batches.front() -= cleared;
      }
    });
  });

  const auto make_depstrtxfer_cmplt = [](uint8_t ep_num, uint32_t rsrc_id) -> uint32_t {
    return ((ep_num & 0x1fu) << 1u) | (DEPEVT_CMD_CMPLT << 6u) | ((rsrc_id & 0x7fu) << 16u) |
           ((DEPCMD::DEPSTRTXFER & 0xfu) << 24u);
  };

  dut_.RunInDriverContext([&](Dwc3& drv) {
    // Case 1: Physical disconnect / stop teardown where StopActiveTransfers() records in-flight
    // DEPSTRTXFER starts (kStartingSingle -> stale_starts_to_end == 1) on EP0 OUT and user
    // endpoint 2, followed by StopEvents() while both link_connected_ and is_active() are false
    // and power_on_ is true. Position event_fifo_ two slots before wraparound and split the unread
    // events across two GEVNTCOUNT batches so older retired DEPSTRTXFER completions (10, 20) sit
    // before wraparound in batch 1 and newer in-flight completions (11, 21) sit after wraparound
    // in batch 2.
    Dwc3TestHelper::SetControllerStarted(drv, true);
    Dwc3TestHelper::EnableEp0(drv);
    Dwc3TestHelper::Ep0QueueSetup(drv);

    auto* uep2 = Dwc3TestHelper::GetUserEndpoint(drv, 2);
    ASSERT_NE(uep2, nullptr);
    ASSERT_OK(Dwc3TestHelper::InitFifo(drv, 2, false));
    Dwc3TestHelper::EpEnable(drv, uep2->ep, true);
    uep2->ep.transfer_state = Dwc3TestHelper::TransferState::kStartingSingle;

    Dwc3TestHelper::StopActiveTransfers(drv);
    EXPECT_NE(dalepena_val.load() & ((1u << 0) | (1u << 2)), 0u);

    Dwc3TestHelper::SetControllerStarted(drv, false);
    ASSERT_FALSE(Dwc3TestHelper::IsActive(drv));
    ASSERT_TRUE(Dwc3TestHelper::GetPowerOn(drv));

    const size_t total_slots = Dwc3TestHelper::EventFifoTotalSlots(drv);
    ASSERT_GT(total_slots, 2u);
    Dwc3TestHelper::AdvanceEventFifo(drv, total_slots - 2);
    Dwc3TestHelper::PushEventToEventFifo(drv, make_depstrtxfer_cmplt(0, 10));
    Dwc3TestHelper::PushEventToEventFifo(drv, make_depstrtxfer_cmplt(2, 20));
    Dwc3TestHelper::PushEventToEventFifo(drv, make_depstrtxfer_cmplt(0, 11));
    Dwc3TestHelper::PushEventToEventFifo(drv, make_depstrtxfer_cmplt(2, 21));
    pending_event_batches = {2 * sizeof(uint32_t), 2 * sizeof(uint32_t)};

    Dwc3TestHelper::StopEvents(drv);

    ASSERT_EQ(ep0_out_ended_rsrc_ids.size(), 1u);
    EXPECT_EQ(ep0_out_ended_rsrc_ids[0], 11u);
    ASSERT_EQ(ep2_ended_rsrc_ids.size(), 1u);
    EXPECT_EQ(ep2_ended_rsrc_ids[0], 21u);
    EXPECT_NE(dalepena_during_ep0_end & (1u << 0), 0u);
    EXPECT_NE(dalepena_during_ep2_end & (1u << 2), 0u);
    EXPECT_EQ(dalepena_val.load() & ((1u << 0) | (1u << 2)), 0u);
    EXPECT_EQ(Dwc3TestHelper::GetEpRsrcId(drv, 0), Endpoint::kInvalidResourceId);
    EXPECT_EQ(Dwc3TestHelper::GetEpRsrcId(drv, 2), Endpoint::kInvalidResourceId);
    EXPECT_EQ(Dwc3TestHelper::GetEpQueuedTrbs(drv, 0), 0u);
    EXPECT_TRUE(Dwc3TestHelper::IsSharedFifoEmpty(drv));
    EXPECT_TRUE(pending_event_batches.empty());

    // Case 2: When stale_starts_to_end == 0, StopEvents() drains GEVNTCOUNT without issuing
    // spurious DEPENDXFER commands for already-retired DEPSTRTXFER completion events.
    ep0_out_ended_rsrc_ids.clear();
    ep2_ended_rsrc_ids.clear();
    Dwc3TestHelper::PushEventToEventFifo(drv, make_depstrtxfer_cmplt(0, 30));
    Dwc3TestHelper::PushEventToEventFifo(drv, make_depstrtxfer_cmplt(2, 40));
    pending_event_batches = {2 * sizeof(uint32_t)};

    Dwc3TestHelper::StopEvents(drv);

    EXPECT_TRUE(ep0_out_ended_rsrc_ids.empty());
    EXPECT_TRUE(ep2_ended_rsrc_ids.empty());
    EXPECT_TRUE(pending_event_batches.empty());
  });

  TearDownAndPowerOffDriver();
}

TEST_F(UnmanagedTestFixture, WatchDeviceStateSetConfigurationZeroTransitionsToAddress) {
  FakeUsbDciInterface fake_dci;
  SetUpAndPowerOnDriver();
  auto binding = BindDciInterface(&fake_dci);

  auto policy_client_end = dut_.Connect<fuchsia_hardware_usb_policy::Service::Controller>();
  ASSERT_TRUE(policy_client_end.is_ok());
  fidl::SyncClient<fuchsia_hardware_usb_policy::Controller> policy{std::move(*policy_client_end)};

  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::EnableEp0(drv);
    Dwc3TestHelper::SetEp0CurSpeed(drv, fdescriptor::wire::UsbSpeed::kSuper);
    Dwc3TestHelper::SetControllerStarted(drv, true);
    Dwc3TestHelper::Ep0QueueSetup(drv);
    Dwc3TestHelper::SetEp0State(drv, Dwc3TestHelper::State::Setup);

    auto set_addr = MakeSetupPacket(
        kStandardDeviceOut, fidl::ToUnderlying(fdescriptor::StandardRequest::kSetAddress), 7, 0, 0);
    Dwc3TestHelper::SimulateSetupReceived(drv, set_addr);
    Dwc3TestHelper::SimulateStatusPhase(drv, /*is_in=*/true);
  });
  dut_.runtime().RunUntilIdle();

  {
    auto watch = policy->WatchDeviceState();
    ASSERT_TRUE(watch.is_ok());
    EXPECT_EQ(watch->state(), fuchsia_hardware_usb_policy::DeviceState::kAddress);
    EXPECT_EQ(watch->address(), 7u);
  }

  // SET_CONFIGURATION(1) -> kConfigured (address 7 preserved)
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto set_cfg1 = MakeSetupPacket(
        kStandardDeviceOut, fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration), 1,
        0, 0);
    Dwc3TestHelper::SimulateSetupReceived(drv, set_cfg1);
  });

  {
    auto watch = policy->WatchDeviceState();
    ASSERT_TRUE(watch.is_ok());
    EXPECT_EQ(watch->state(), fuchsia_hardware_usb_policy::DeviceState::kConfigured);
    EXPECT_EQ(watch->address(), 7u);
  }
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { Dwc3TestHelper::SimulateStatusPhase(drv, /*is_in=*/true); });

  // SET_CONFIGURATION(0) -> kAddress (address 7 preserved)
  dut_.RunInDriverContext([&](Dwc3& drv) {
    auto set_cfg0 = MakeSetupPacket(
        kStandardDeviceOut, fidl::ToUnderlying(fdescriptor::StandardRequest::kSetConfiguration), 0,
        0, 0);
    Dwc3TestHelper::SimulateSetupReceived(drv, set_cfg0);
  });

  {
    auto watch = policy->WatchDeviceState();
    ASSERT_TRUE(watch.is_ok());
    EXPECT_EQ(watch->state(), fuchsia_hardware_usb_policy::DeviceState::kAddress);
    EXPECT_EQ(watch->address(), 7u);
  }
  dut_.RunInDriverContext(
      [&](Dwc3& drv) { Dwc3TestHelper::SimulateStatusPhase(drv, /*is_in=*/true); });

  if (binding.has_value()) {
    binding->Unbind();
    dut_.runtime().RunUntilIdle();
  }
  TearDownAndPowerOffDriver();
}

TEST_F(UnmanagedTestFixture, WatchDeviceStateSuspendAndWakeupRestoresPriorState) {
  SetUpAndPowerOnDriver();

  auto policy_client_end = dut_.Connect<fuchsia_hardware_usb_policy::Service::Controller>();
  ASSERT_TRUE(policy_client_end.is_ok());
  fidl::SyncClient<fuchsia_hardware_usb_policy::Controller> policy{std::move(*policy_client_end)};

  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::SetDeviceAddress(drv, 9);
    Dwc3TestHelper::SetDeviceState(drv, fuchsia_hardware_usb_policy::DeviceState::kConfigured);
  });

  {
    auto watch = policy->WatchDeviceState();
    ASSERT_TRUE(watch.is_ok());
    EXPECT_EQ(watch->state(), fuchsia_hardware_usb_policy::DeviceState::kConfigured);
    EXPECT_EQ(watch->address(), 9u);
  }

  // USB2 L1 sleep (USBLNKST_SLEEP = 2) on DEVT_SUSPEND_ENTRY must NOT enter kSuspended.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    const uint32_t l1_sleep_evt = (DSTS::USBLNKST_SLEEP << DEVT_INFO_START) |
                                  (DEVT_SUSPEND_ENTRY << DEVT_TYPE_START) | DEVT_NON_EP;
    Dwc3TestHelper::HandleEvent(drv, l1_sleep_evt);
    EXPECT_EQ(Dwc3TestHelper::GetDeviceState(drv),
              fuchsia_hardware_usb_policy::wire::DeviceState::kConfigured);
  });

  // DEVT_SUSPEND_ENTRY when in kNotAttached or kAttached must NOT enter kSuspended.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::SetDeviceState(drv, fuchsia_hardware_usb_policy::DeviceState::kNotAttached);
    const uint32_t suspend_evt = (DSTS::USBLNKST_U3 << DEVT_INFO_START) |
                                 (DEVT_SUSPEND_ENTRY << DEVT_TYPE_START) | DEVT_NON_EP;
    Dwc3TestHelper::HandleEvent(drv, suspend_evt);
    EXPECT_EQ(Dwc3TestHelper::GetDeviceState(drv),
              fuchsia_hardware_usb_policy::wire::DeviceState::kNotAttached);

    Dwc3TestHelper::SetDeviceState(drv, fuchsia_hardware_usb_policy::DeviceState::kAttached);
    Dwc3TestHelper::HandleEvent(drv, suspend_evt);
    EXPECT_EQ(Dwc3TestHelper::GetDeviceState(drv),
              fuchsia_hardware_usb_policy::wire::DeviceState::kAttached);

    Dwc3TestHelper::SetDeviceState(drv, fuchsia_hardware_usb_policy::DeviceState::kConfigured);
  });

  // DEVT_SUSPEND_ENTRY (U3 / L2 suspend) -> kSuspended; DEVT_REMOTE_WAKEUP -> restores kConfigured.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    const uint32_t suspend_evt = (DSTS::USBLNKST_U3 << DEVT_INFO_START) |
                                 (DEVT_SUSPEND_ENTRY << DEVT_TYPE_START) | DEVT_NON_EP;
    Dwc3TestHelper::HandleEvent(drv, suspend_evt);
  });

  {
    auto watch = policy->WatchDeviceState();
    ASSERT_TRUE(watch.is_ok());
    EXPECT_EQ(watch->state(), fuchsia_hardware_usb_policy::DeviceState::kSuspended);
    EXPECT_EQ(watch->address(), 9u);
  }

  dut_.RunInDriverContext([&](Dwc3& drv) {
    const uint32_t wakeup_evt = (DEVT_REMOTE_WAKEUP << DEVT_TYPE_START) | DEVT_NON_EP;
    Dwc3TestHelper::HandleEvent(drv, wakeup_evt);
  });

  {
    auto watch = policy->WatchDeviceState();
    ASSERT_TRUE(watch.is_ok());
    EXPECT_EQ(watch->state(), fuchsia_hardware_usb_policy::DeviceState::kConfigured);
    EXPECT_EQ(watch->address(), 9u);
  }

  // Suspending while in kAddress -> kSuspended, and DEVT_REMOTE_WAKEUP -> restores kAddress.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::SetDeviceState(drv, fuchsia_hardware_usb_policy::DeviceState::kAddress);
    const uint32_t suspend_evt = (DSTS::USBLNKST_U3 << DEVT_INFO_START) |
                                 (DEVT_SUSPEND_ENTRY << DEVT_TYPE_START) | DEVT_NON_EP;
    Dwc3TestHelper::HandleEvent(drv, suspend_evt);
  });

  {
    auto watch = policy->WatchDeviceState();
    ASSERT_TRUE(watch.is_ok());
    EXPECT_EQ(watch->state(), fuchsia_hardware_usb_policy::DeviceState::kSuspended);
    EXPECT_EQ(watch->address(), 9u);
  }

  dut_.RunInDriverContext([&](Dwc3& drv) {
    const uint32_t wakeup_evt = (DEVT_REMOTE_WAKEUP << DEVT_TYPE_START) | DEVT_NON_EP;
    Dwc3TestHelper::HandleEvent(drv, wakeup_evt);
  });

  {
    auto watch = policy->WatchDeviceState();
    ASSERT_TRUE(watch.is_ok());
    EXPECT_EQ(watch->state(), fuchsia_hardware_usb_policy::DeviceState::kAddress);
    EXPECT_EQ(watch->address(), 9u);
  }

  TearDownAndPowerOffDriver();
}

TEST_F(UnmanagedTestFixture, WatchDeviceStateStopControllerReportsPoweredOrNotAttached) {
  SetUpAndPowerOnDriver();

  auto policy_client_end = dut_.Connect<fuchsia_hardware_usb_policy::Service::Controller>();
  ASSERT_TRUE(policy_client_end.is_ok());
  fidl::SyncClient<fuchsia_hardware_usb_policy::Controller> policy{std::move(*policy_client_end)};

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_TRUE(dci_service.is_ok());
  fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};

  // When power_on_ && link_connected_, StopController transitions from kConfigured to kPowered.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::SetPowerOn(drv, true);
    Dwc3TestHelper::SetLinkConnected(drv, true);
    Dwc3TestHelper::SetControllerStarted(drv, true);
    Dwc3TestHelper::SetDeviceAddress(drv, 5);
    Dwc3TestHelper::SetDeviceState(drv, fuchsia_hardware_usb_policy::DeviceState::kConfigured);
  });

  {
    auto res = dci->StopController();
    ASSERT_TRUE(res.ok());
    ASSERT_TRUE(res.value().is_ok());
  }

  {
    auto watch = policy->WatchDeviceState();
    ASSERT_TRUE(watch.is_ok());
    EXPECT_EQ(watch->state(), fuchsia_hardware_usb_policy::DeviceState::kPowered);
    EXPECT_EQ(watch->address(), 0u);
  }

  // When link_connected_ is false, StopController transitions to kNotAttached.
  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::SetLinkConnected(drv, false);
    Dwc3TestHelper::SetControllerStarted(drv, true);
    Dwc3TestHelper::SetDeviceState(drv, fuchsia_hardware_usb_policy::DeviceState::kDefault);
  });

  {
    auto res = dci->StopController();
    ASSERT_TRUE(res.ok());
    ASSERT_TRUE(res.value().is_ok());
  }

  {
    auto watch = policy->WatchDeviceState();
    ASSERT_TRUE(watch.is_ok());
    EXPECT_EQ(watch->state(), fuchsia_hardware_usb_policy::DeviceState::kNotAttached);
    EXPECT_EQ(watch->address(), 0u);
  }

  TearDownAndPowerOffDriver();
}

TEST_F(UnmanagedTestFixture,
       BootUnpluggedStartControllerBeforeInitialDisconnectSkipsStartPeripheralMode) {
  FakeUsbDciInterface fake_dci;
  std::atomic<uint32_t> set_connected_false_count{0};
  std::atomic<uint32_t> set_connected_true_count{0};
  fake_dci.SetSetConnectedCallback([&](bool connected) {
    if (connected) {
      set_connected_true_count.fetch_add(1);
    } else {
      set_connected_false_count.fetch_add(1);
    }
  });

  auto run_stop_set_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto reset_count = std::make_shared<std::atomic<uint32_t>>(0);

  auto cleanup_dctl = fit::defer([this]() {
    dut_.RunInEnvironmentTypeContext([this](Environment& env) {
      env.reg_region()[DCTL::Get().addr()].SetWriteCallback(
          [this](uint64_t val) { Write_DCTL(static_cast<uint32_t>(val)); });
    });
  });

  dut_.RunInEnvironmentTypeContext([this, run_stop_set_count, reset_count](Environment& env) {
    // Hold the initial WatchConnectStatusChanged hanging get so we observe the boot window
    // where power_on_ == true and link_connected_ == false.
    env.usb_phy().set_connection_status_observer_called(true);
    env.reg_region()[DCTL::Get().addr()].SetWriteCallback(
        [this, run_stop_set_count, reset_count](uint64_t val) {
          const auto dctl = DCTL::Get().FromValue(static_cast<uint32_t>(val));
          if (dctl.RUN_STOP() == 1) {
            run_stop_set_count->fetch_add(1);
          }
          if (dctl.CSFTRST() == 1) {
            reset_count->fetch_add(1);
          }
          Write_DCTL(static_cast<uint32_t>(val));
        });
  });

  ASSERT_OK(StartDriverWithoutPlatformExtension());
  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  auto dci_binding = BindDciInterface(&fake_dci);

  dut_.RunInDriverContext([](Dwc3& drv) {
    EXPECT_TRUE(Dwc3TestHelper::GetPowerOn(drv));
    EXPECT_FALSE(Dwc3TestHelper::GetLinkConnected(drv));
    EXPECT_FALSE(Dwc3TestHelper::IsPeripheralStarted(drv));
  });
  EXPECT_EQ(run_stop_set_count->load(), 0u);
  EXPECT_EQ(DCTL::Get().FromValue(Read_DCTL()).RUN_STOP(), 0u);

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_OK(dci_service.status_value());
  fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};

  // Calling StartController() before the PHY delivers its initial connection status must defer
  // StartPeripheralMode() and never assert DCTL.RUN_STOP.
  auto start_res = dci->StartController();
  ASSERT_OK(start_res.status());
  ASSERT_TRUE(start_res.value().is_ok());

  EXPECT_EQ(run_stop_set_count->load(), 0u);
  EXPECT_EQ(DCTL::Get().FromValue(Read_DCTL()).RUN_STOP(), 0u);
  EXPECT_EQ(set_connected_false_count.load(), 0u);
  EXPECT_EQ(set_connected_true_count.load(), 0u);
  dut_.RunInDriverContext([](Dwc3& drv) {
    EXPECT_TRUE(Dwc3TestHelper::GetPowerOn(drv));
    EXPECT_FALSE(Dwc3TestHelper::GetLinkConnected(drv));
    EXPECT_FALSE(Dwc3TestHelper::IsPeripheralStarted(drv));
  });

  // Deliver the initial disconnect status: the driver notifies DCI SetConnected(false), powers
  // down cleanly without ever setting DCTL.RUN_STOP = 1, notifies the PHY, and re-arms the
  // ConnectionWatcher.
  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    env.usb_phy().completion()->Reset();
    env.usb_phy().TriggerConnection(false);
  });
  dut_.runtime().RunUntilIdle();
  WaitForPhy();
  dut_.runtime().RunUntil([&]() {
    size_t reports = 0;
    dut_.RunInEnvironmentTypeContext(
        [&](Environment& env) { reports = env.usb_phy().disconnected_reports(); });
    return reports == 1u;
  });

  EXPECT_EQ(run_stop_set_count->load(), 0u);
  EXPECT_EQ(DCTL::Get().FromValue(Read_DCTL()).RUN_STOP(), 0u);
  EXPECT_EQ(set_connected_false_count.load(), 1u);
  EXPECT_EQ(set_connected_true_count.load(), 0u);
  const uint32_t resets_after_initial_disconnect = reset_count->load();
  dut_.RunInDriverContext([](Dwc3& drv) {
    EXPECT_FALSE(Dwc3TestHelper::GetPowerOn(drv));
    EXPECT_FALSE(Dwc3TestHelper::GetLinkConnected(drv));
    EXPECT_FALSE(Dwc3TestHelper::IsPeripheralStarted(drv));
    EXPECT_EQ(Dwc3TestHelper::GetDeviceState(drv),
              fuchsia_hardware_usb_policy::wire::DeviceState::kNotAttached);
  });

  // Deliver a second redundant disconnect while !power_on_: it must skip hardware MMIO and
  // NotifyDciDisconnectedThen (no second SetConnected(false)), still notify the PHY and re-arm
  // ConnectionWatcher, and never assert DCTL.RUN_STOP = 1.
  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    env.usb_phy().completion()->Reset();
    env.usb_phy().TriggerConnection(false);
  });
  dut_.runtime().RunUntilIdle();
  WaitForPhy();
  dut_.runtime().RunUntil([&]() {
    size_t reports = 0;
    dut_.RunInEnvironmentTypeContext(
        [&](Environment& env) { reports = env.usb_phy().disconnected_reports(); });
    return reports == 2u;
  });
  dut_.runtime().RunUntilIdle();

  EXPECT_EQ(run_stop_set_count->load(), 0u);
  EXPECT_EQ(DCTL::Get().FromValue(Read_DCTL()).RUN_STOP(), 0u);
  EXPECT_EQ(set_connected_false_count.load(), 1u);
  EXPECT_EQ(set_connected_true_count.load(), 0u);
  EXPECT_EQ(reset_count->load(), resets_after_initial_disconnect);
  dut_.RunInDriverContext([](Dwc3& drv) {
    EXPECT_FALSE(Dwc3TestHelper::GetPowerOn(drv));
    EXPECT_FALSE(Dwc3TestHelper::GetLinkConnected(drv));
    EXPECT_FALSE(Dwc3TestHelper::IsPeripheralStarted(drv));
  });

  if (dci_binding.has_value()) {
    dci_binding->Unbind();
    dut_.runtime().RunUntilIdle();
  }

  EXPECT_OK(dut_.StopDriver().status_value());
}

TEST_F(UnmanagedTestFixture, BootPluggedStartControllerBeforeAndAfterConnectStartsPeripheralOnce) {
  auto run_stop_set_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep0_start_xfer_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto devten_write_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto unmasked_dctl_writes = std::make_shared<std::atomic<uint32_t>>(0);

  auto cleanup_dctl = fit::defer([this]() {
    dut_.RunInEnvironmentTypeContext([this](Environment& env) {
      env.reg_region()[DCTL::Get().addr()].SetWriteCallback(
          [this](uint64_t val) { Write_DCTL(static_cast<uint32_t>(val)); });
    });
  });
  auto cleanup_depcmd0 = DeferClearDepcmdCallbacks(0);
  auto cleanup_devten = fit::defer([this]() {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      env.reg_region()[DEVTEN::Get().addr()].SetWriteCallback([](uint64_t) {});
    });
  });

  // Pre-seed write-trigger ULSTCHNGREQ and KeepConnect bits before ResetHw() so we verify DCTL
  // RMW writes mask both fields to 0.
  Write_DCTL(DCTL::Get().FromValue(0).set_ULSTCHNGREQ(5).set_KeepConnect(1).reg_value());

  dut_.RunInEnvironmentTypeContext([this, run_stop_set_count, ep0_start_xfer_count,
                                    devten_write_count, unmasked_dctl_writes](Environment& env) {
    // Hold the initial WatchConnectStatusChanged hanging get so StartController() runs first.
    env.usb_phy().set_connection_status_observer_called(true);
    env.reg_region()[DCTL::Get().addr()].SetWriteCallback(
        [this, run_stop_set_count, unmasked_dctl_writes](uint64_t val) {
          const auto dctl = DCTL::Get().FromValue(static_cast<uint32_t>(val));
          if (dctl.ULSTCHNGREQ() != 0 || dctl.KeepConnect() != 0) {
            unmasked_dctl_writes->fetch_add(1);
          }
          if (dctl.RUN_STOP() == 1) {
            run_stop_set_count->fetch_add(1);
          }
          Write_DCTL(static_cast<uint32_t>(val));
        });
    env.reg_region()[DEPCMD::Get(0).addr()].SetReadCallback([]() -> uint32_t { return 0; });
    env.reg_region()[DEPCMD::Get(0).addr()].SetWriteCallback([ep0_start_xfer_count](uint64_t val) {
      if (DEPCMD::Get(0).FromValue(static_cast<uint32_t>(val)).CMDTYP() == DEPCMD::DEPSTRTXFER) {
        ep0_start_xfer_count->fetch_add(1);
      }
    });
    env.reg_region()[DEVTEN::Get().addr()].SetWriteCallback(
        [devten_write_count](uint64_t) { devten_write_count->fetch_add(1); });
  });

  ASSERT_OK(StartDriverWithoutPlatformExtension());
  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_OK(dci_service.status_value());
  fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};

  // StartController() before initial WatchConnectStatusChanged(true) must defer peripheral start.
  auto start_res = dci->StartController();
  ASSERT_OK(start_res.status());
  ASSERT_TRUE(start_res.value().is_ok());

  EXPECT_EQ(run_stop_set_count->load(), 0u);
  EXPECT_EQ(ep0_start_xfer_count->load(), 0u);
  EXPECT_EQ(devten_write_count->load(), 0u);
  EXPECT_EQ(DCTL::Get().FromValue(Read_DCTL()).RUN_STOP(), 0u);
  dut_.RunInDriverContext(
      [](Dwc3& drv) { EXPECT_FALSE(Dwc3TestHelper::IsPeripheralStarted(drv)); });

  // Pre-seed ULSTCHNGREQ and KeepConnect again before StartPeripheralMode() asserts RUN_STOP=1.
  Write_DCTL(DCTL::Get().FromValue(Read_DCTL()).set_ULSTCHNGREQ(5).set_KeepConnect(1).reg_value());

  // Delivering WatchConnectStatusChanged(true) starts peripheral mode exactly once.
  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    env.usb_phy().completion()->Reset();
    env.usb_phy().TriggerConnection(true);
  });
  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  EXPECT_EQ(unmasked_dctl_writes->load(), 0u);
  EXPECT_EQ(run_stop_set_count->load(), 1u);
  EXPECT_EQ(ep0_start_xfer_count->load(), 1u);
  EXPECT_EQ(devten_write_count->load(), 1u);
  EXPECT_EQ(DCTL::Get().FromValue(Read_DCTL()).RUN_STOP(), 1u);
  dut_.RunInDriverContext([](Dwc3& drv) {
    EXPECT_TRUE(Dwc3TestHelper::GetPowerOn(drv));
    EXPECT_TRUE(Dwc3TestHelper::GetLinkConnected(drv));
    EXPECT_TRUE(Dwc3TestHelper::IsPeripheralStarted(drv));
  });

  // A redundant connect notification must not re-enter StartPeripheralMode() or StartEvents().
  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    env.usb_phy().completion()->Reset();
    env.usb_phy().TriggerConnection(true);
  });
  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  EXPECT_EQ(run_stop_set_count->load(), 1u);
  EXPECT_EQ(ep0_start_xfer_count->load(), 1u);
  EXPECT_EQ(devten_write_count->load(), 1u);
  EXPECT_EQ(DCTL::Get().FromValue(Read_DCTL()).RUN_STOP(), 1u);

  // Calling StartController() a second time while already started must also be a no-op.
  auto second_start_res = dci->StartController();
  ASSERT_OK(second_start_res.status());
  ASSERT_TRUE(second_start_res.value().is_ok());

  EXPECT_EQ(run_stop_set_count->load(), 1u);
  EXPECT_EQ(ep0_start_xfer_count->load(), 1u);
  EXPECT_EQ(devten_write_count->load(), 1u);
  EXPECT_EQ(DCTL::Get().FromValue(Read_DCTL()).RUN_STOP(), 1u);

  EXPECT_OK(dut_.StopDriver().status_value());
}

TEST_F(UnmanagedTestFixture, StopControllerClearsPeripheralStartedLatchAndAllowsCleanRestart) {
  auto run_stop_set_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto ep0_start_xfer_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto devten_write_count = std::make_shared<std::atomic<uint32_t>>(0);

  auto cleanup_dctl = fit::defer([this]() {
    dut_.RunInEnvironmentTypeContext([this](Environment& env) {
      env.reg_region()[DCTL::Get().addr()].SetWriteCallback(
          [this](uint64_t val) { Write_DCTL(static_cast<uint32_t>(val)); });
    });
  });
  auto cleanup_depcmd0 = DeferClearDepcmdCallbacks(0);
  auto cleanup_devten = fit::defer([this]() {
    dut_.RunInEnvironmentTypeContext([](Environment& env) {
      env.reg_region()[DEVTEN::Get().addr()].SetWriteCallback([](uint64_t) {});
    });
  });

  dut_.RunInEnvironmentTypeContext([this, run_stop_set_count, ep0_start_xfer_count,
                                    devten_write_count](Environment& env) {
    env.usb_phy().set_initial_connected(true);
    env.reg_region()[DCTL::Get().addr()].SetWriteCallback([this, run_stop_set_count](uint64_t val) {
      if (DCTL::Get().FromValue(static_cast<uint32_t>(val)).RUN_STOP() == 1) {
        run_stop_set_count->fetch_add(1);
      }
      Write_DCTL(static_cast<uint32_t>(val));
    });
    env.reg_region()[DEPCMD::Get(0).addr()].SetReadCallback([]() -> uint32_t { return 0; });
    env.reg_region()[DEPCMD::Get(0).addr()].SetWriteCallback([ep0_start_xfer_count](uint64_t val) {
      if (DEPCMD::Get(0).FromValue(static_cast<uint32_t>(val)).CMDTYP() == DEPCMD::DEPSTRTXFER) {
        ep0_start_xfer_count->fetch_add(1);
      }
    });
    env.reg_region()[DEVTEN::Get().addr()].SetWriteCallback(
        [devten_write_count](uint64_t) { devten_write_count->fetch_add(1); });
  });

  ASSERT_OK(StartDriverWithoutPlatformExtension());
  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_OK(dci_service.status_value());
  fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};

  auto start_res = dci->StartController();
  ASSERT_OK(start_res.status());
  ASSERT_TRUE(start_res.value().is_ok());

  EXPECT_EQ(run_stop_set_count->load(), 1u);
  EXPECT_EQ(ep0_start_xfer_count->load(), 1u);
  EXPECT_EQ(devten_write_count->load(), 1u);
  EXPECT_EQ(DCTL::Get().FromValue(Read_DCTL()).RUN_STOP(), 1u);
  dut_.RunInDriverContext([](Dwc3& drv) {
    EXPECT_TRUE(Dwc3TestHelper::GetPowerOn(drv));
    EXPECT_TRUE(Dwc3TestHelper::GetLinkConnected(drv));
    EXPECT_TRUE(Dwc3TestHelper::IsPeripheralStarted(drv));
  });

  // StopController() resets the hardware, clears DCTL.RUN_STOP, and clears peripheral_started_.
  auto stop_res = dci->StopController();
  ASSERT_OK(stop_res.status());
  ASSERT_TRUE(stop_res.value().is_ok());

  EXPECT_EQ(run_stop_set_count->load(), 1u);
  EXPECT_EQ(DCTL::Get().FromValue(Read_DCTL()).RUN_STOP(), 0u);
  dut_.RunInDriverContext([](Dwc3& drv) {
    EXPECT_TRUE(Dwc3TestHelper::GetPowerOn(drv));
    EXPECT_TRUE(Dwc3TestHelper::GetLinkConnected(drv));
    EXPECT_FALSE(Dwc3TestHelper::IsPeripheralStarted(drv));
  });

  // Restarting the controller while still connected must run StartPeripheralMode() cleanly again.
  auto restart_res = dci->StartController();
  ASSERT_OK(restart_res.status());
  ASSERT_TRUE(restart_res.value().is_ok());

  EXPECT_EQ(run_stop_set_count->load(), 2u);
  EXPECT_EQ(ep0_start_xfer_count->load(), 2u);
  EXPECT_EQ(devten_write_count->load(), 2u);
  EXPECT_EQ(DCTL::Get().FromValue(Read_DCTL()).RUN_STOP(), 1u);
  dut_.RunInDriverContext([](Dwc3& drv) {
    EXPECT_TRUE(Dwc3TestHelper::GetPowerOn(drv));
    EXPECT_TRUE(Dwc3TestHelper::GetLinkConnected(drv));
    EXPECT_TRUE(Dwc3TestHelper::IsPeripheralStarted(drv));
  });

  EXPECT_OK(dut_.StopDriver().status_value());
}

TEST_F(UnmanagedTestFixture, ConnectionWatcherFrameworkErrorFallsBackToStartPeripheralMode) {
  auto run_stop_set_count = std::make_shared<std::atomic<uint32_t>>(0);

  auto cleanup_dctl = fit::defer([this]() {
    dut_.RunInEnvironmentTypeContext([this](Environment& env) {
      env.reg_region()[DCTL::Get().addr()].SetWriteCallback(
          [this](uint64_t val) { Write_DCTL(static_cast<uint32_t>(val)); });
    });
  });

  dut_.RunInEnvironmentTypeContext([this, run_stop_set_count](Environment& env) {
    env.usb_phy().set_connection_status_observer_called(true);
    env.reg_region()[DCTL::Get().addr()].SetWriteCallback([this, run_stop_set_count](uint64_t val) {
      if (DCTL::Get().FromValue(static_cast<uint32_t>(val)).RUN_STOP() == 1) {
        run_stop_set_count->fetch_add(1);
      }
      Write_DCTL(static_cast<uint32_t>(val));
    });
  });

  ASSERT_OK(StartDriverWithoutPlatformExtension());
  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_OK(dci_service.status_value());
  fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};

  auto start_res = dci->StartController();
  ASSERT_OK(start_res.status());
  ASSERT_TRUE(start_res.value().is_ok());

  EXPECT_EQ(run_stop_set_count->load(), 0u);
  EXPECT_EQ(DCTL::Get().FromValue(Read_DCTL()).RUN_STOP(), 0u);
  dut_.RunInDriverContext([](Dwc3& drv) {
    EXPECT_FALSE(Dwc3TestHelper::IsPeripheralStarted(drv));
    EXPECT_EQ(Dwc3TestHelper::GetConnectionWatcherState(drv),
              Dwc3TestHelper::ConnectionWatcherState::kProbing);
  });

  // Closing ConnectionWatcher with a framework error before any connect event clears the dead
  // client, transitions kProbing -> kAbsent, and falls back to starting peripheral mode instead of
  // wedging DCTL.RUN_STOP.
  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    env.usb_phy().set_expect_connection_status_observer_call(false);
    env.usb_phy().CloseConnectionWatcherBindings();
  });
  dut_.runtime().RunUntil([&]() {
    bool started = false;
    dut_.RunInDriverContext([&](Dwc3& drv) { started = Dwc3TestHelper::IsPeripheralStarted(drv); });
    return started;
  });

  EXPECT_EQ(run_stop_set_count->load(), 1u);
  EXPECT_EQ(DCTL::Get().FromValue(Read_DCTL()).RUN_STOP(), 1u);
  dut_.RunInDriverContext([](Dwc3& drv) {
    EXPECT_TRUE(Dwc3TestHelper::GetPowerOn(drv));
    EXPECT_FALSE(Dwc3TestHelper::GetLinkConnected(drv));
    EXPECT_TRUE(Dwc3TestHelper::IsPeripheralStarted(drv));
    EXPECT_EQ(Dwc3TestHelper::GetConnectionWatcherState(drv),
              Dwc3TestHelper::ConnectionWatcherState::kAbsent);
  });

  EXPECT_OK(dut_.StopDriver().status_value());
}

TEST_F(UnmanagedTestFixture,
       ConnectionWatcherPeerClosedAfterReplyDoesNotFallBackToStartPeripheralMode) {
  auto run_stop_set_count = std::make_shared<std::atomic<uint32_t>>(0);

  auto cleanup_dctl = fit::defer([this]() {
    dut_.RunInEnvironmentTypeContext([this](Environment& env) {
      env.reg_region()[DCTL::Get().addr()].SetWriteCallback(
          [this](uint64_t val) { Write_DCTL(static_cast<uint32_t>(val)); });
    });
  });

  dut_.RunInEnvironmentTypeContext([this, run_stop_set_count](Environment& env) {
    env.usb_phy().set_initial_connected(true);
    env.reg_region()[DCTL::Get().addr()].SetWriteCallback([this, run_stop_set_count](uint64_t val) {
      if (DCTL::Get().FromValue(static_cast<uint32_t>(val)).RUN_STOP() == 1) {
        run_stop_set_count->fetch_add(1);
      }
      Write_DCTL(static_cast<uint32_t>(val));
    });
  });

  ASSERT_OK(StartDriverWithoutPlatformExtension());
  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  dut_.RunInDriverContext([](Dwc3& drv) {
    EXPECT_EQ(Dwc3TestHelper::GetConnectionWatcherState(drv),
              Dwc3TestHelper::ConnectionWatcherState::kActive);
  });

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_OK(dci_service.status_value());
  fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};

  auto start_res = dci->StartController();
  ASSERT_OK(start_res.status());
  ASSERT_TRUE(start_res.value().is_ok());
  EXPECT_EQ(run_stop_set_count->load(), 1u);

  // StopController() clears peripheral_started_ while power_on_ and link_connected_ remain true.
  auto stop_res = dci->StopController();
  ASSERT_OK(stop_res.status());
  ASSERT_TRUE(stop_res.value().is_ok());
  dut_.RunInDriverContext(
      [](Dwc3& drv) { EXPECT_FALSE(Dwc3TestHelper::IsPeripheralStarted(drv)); });

  // Mid-session PEER_CLOSED after an initial valid reply transitions kActive -> kLost and must
  // not fall back to StartPeripheralMode().
  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    env.usb_phy().set_expect_connection_status_observer_call(false);
    env.usb_phy().CloseConnectionWatcherBindings();
  });
  dut_.runtime().RunUntil([&]() {
    Dwc3TestHelper::ConnectionWatcherState state = Dwc3TestHelper::ConnectionWatcherState::kAbsent;
    dut_.RunInDriverContext(
        [&](Dwc3& drv) { state = Dwc3TestHelper::GetConnectionWatcherState(drv); });
    return state == Dwc3TestHelper::ConnectionWatcherState::kLost;
  });

  EXPECT_EQ(run_stop_set_count->load(), 1u);
  EXPECT_EQ(DCTL::Get().FromValue(Read_DCTL()).RUN_STOP(), 0u);
  dut_.RunInDriverContext(
      [](Dwc3& drv) { EXPECT_FALSE(Dwc3TestHelper::IsPeripheralStarted(drv)); });

  // Subsequent StartController() while kLost must also stay stopped.
  auto restart_res = dci->StartController();
  ASSERT_OK(restart_res.status());
  ASSERT_TRUE(restart_res.value().is_ok());
  EXPECT_EQ(run_stop_set_count->load(), 1u);
  EXPECT_EQ(DCTL::Get().FromValue(Read_DCTL()).RUN_STOP(), 0u);
  dut_.RunInDriverContext(
      [](Dwc3& drv) { EXPECT_FALSE(Dwc3TestHelper::IsPeripheralStarted(drv)); });

  EXPECT_OK(dut_.StopDriver().status_value());
}

TEST_F(UnmanagedTestFixture,
       ConnectionWatcherDomainCanceledTransitionsToLostWithoutRearmOrFallback) {
  auto run_stop_set_count = std::make_shared<std::atomic<uint32_t>>(0);

  auto cleanup_dctl = fit::defer([this]() {
    dut_.RunInEnvironmentTypeContext([this](Environment& env) {
      env.reg_region()[DCTL::Get().addr()].SetWriteCallback(
          [this](uint64_t val) { Write_DCTL(static_cast<uint32_t>(val)); });
    });
  });

  dut_.RunInEnvironmentTypeContext([this, run_stop_set_count](Environment& env) {
    env.usb_phy().set_connection_status_observer_called(true);
    env.reg_region()[DCTL::Get().addr()].SetWriteCallback([this, run_stop_set_count](uint64_t val) {
      if (DCTL::Get().FromValue(static_cast<uint32_t>(val)).RUN_STOP() == 1) {
        run_stop_set_count->fetch_add(1);
      }
      Write_DCTL(static_cast<uint32_t>(val));
    });
  });

  ASSERT_OK(StartDriverWithoutPlatformExtension());
  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_OK(dci_service.status_value());
  fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};

  auto start_res = dci->StartController();
  ASSERT_OK(start_res.status());
  ASSERT_TRUE(start_res.value().is_ok());
  EXPECT_EQ(run_stop_set_count->load(), 0u);

  // Domain error ZX_ERR_CANCELED (e.g. PHY teardown canceling parked watchers) transitions to kLost
  // without re-arming or falling back to StartPeripheralMode().
  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    env.usb_phy().set_expect_connection_status_observer_call(false);
    env.usb_phy().ReplyConnectionWatcherError(ZX_ERR_CANCELED);
  });
  dut_.runtime().RunUntil([&]() {
    Dwc3TestHelper::ConnectionWatcherState state = Dwc3TestHelper::ConnectionWatcherState::kAbsent;
    dut_.RunInDriverContext(
        [&](Dwc3& drv) { state = Dwc3TestHelper::GetConnectionWatcherState(drv); });
    return state == Dwc3TestHelper::ConnectionWatcherState::kLost;
  });

  dut_.RunInEnvironmentTypeContext(
      [](Environment& env) { EXPECT_FALSE(env.usb_phy().has_completer()); });
  EXPECT_EQ(run_stop_set_count->load(), 0u);
  EXPECT_EQ(DCTL::Get().FromValue(Read_DCTL()).RUN_STOP(), 0u);
  dut_.RunInDriverContext(
      [](Dwc3& drv) { EXPECT_FALSE(Dwc3TestHelper::IsPeripheralStarted(drv)); });

  // Even after the peer subsequently closes the channel or StartController() is called again,
  // kLost must never fall back to StartPeripheralMode().
  dut_.RunInEnvironmentTypeContext(
      [](Environment& env) { env.usb_phy().CloseConnectionWatcherBindings(); });
  dut_.runtime().RunUntilIdle();

  auto second_start_res = dci->StartController();
  ASSERT_OK(second_start_res.status());
  ASSERT_TRUE(second_start_res.value().is_ok());
  EXPECT_EQ(run_stop_set_count->load(), 0u);
  EXPECT_EQ(DCTL::Get().FromValue(Read_DCTL()).RUN_STOP(), 0u);

  EXPECT_OK(dut_.StopDriver().status_value());
}

TEST_F(UnmanagedTestFixture, ConnectionWatcherTransientDomainErrorThenPeerClosedTransitionsToLost) {
  auto run_stop_set_count = std::make_shared<std::atomic<uint32_t>>(0);

  auto cleanup_dctl = fit::defer([this]() {
    dut_.RunInEnvironmentTypeContext([this](Environment& env) {
      env.reg_region()[DCTL::Get().addr()].SetWriteCallback(
          [this](uint64_t val) { Write_DCTL(static_cast<uint32_t>(val)); });
    });
  });

  dut_.RunInEnvironmentTypeContext([this, run_stop_set_count](Environment& env) {
    env.usb_phy().set_connection_status_observer_called(true);
    env.reg_region()[DCTL::Get().addr()].SetWriteCallback([this, run_stop_set_count](uint64_t val) {
      if (DCTL::Get().FromValue(static_cast<uint32_t>(val)).RUN_STOP() == 1) {
        run_stop_set_count->fetch_add(1);
      }
      Write_DCTL(static_cast<uint32_t>(val));
    });
  });

  ASSERT_OK(StartDriverWithoutPlatformExtension());
  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_OK(dci_service.status_value());
  fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};

  auto start_res = dci->StartController();
  ASSERT_OK(start_res.status());
  ASSERT_TRUE(start_res.value().is_ok());
  EXPECT_EQ(run_stop_set_count->load(), 0u);

  // A transient non-canceled domain error proves a real ConnectionWatcher server is bound, so it
  // promotes kProbing -> kActive and re-arms the hanging get.
  dut_.RunInEnvironmentTypeContext(
      [](Environment& env) { env.usb_phy().ReplyConnectionWatcherError(ZX_ERR_IO); });
  dut_.runtime().RunUntil([&]() {
    Dwc3TestHelper::ConnectionWatcherState state = Dwc3TestHelper::ConnectionWatcherState::kAbsent;
    dut_.RunInDriverContext(
        [&](Dwc3& drv) { state = Dwc3TestHelper::GetConnectionWatcherState(drv); });
    bool rearmed = false;
    dut_.RunInEnvironmentTypeContext(
        [&](Environment& env) { rearmed = env.usb_phy().has_completer(); });
    return state == Dwc3TestHelper::ConnectionWatcherState::kActive && rearmed;
  });

  EXPECT_EQ(run_stop_set_count->load(), 0u);
  EXPECT_EQ(DCTL::Get().FromValue(Read_DCTL()).RUN_STOP(), 0u);

  // Subsequent PEER_CLOSED must therefore transition kActive -> kLost without falling back to
  // unwatched StartPeripheralMode().
  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    env.usb_phy().set_expect_connection_status_observer_call(false);
    env.usb_phy().CloseConnectionWatcherBindings();
  });
  dut_.runtime().RunUntil([&]() {
    Dwc3TestHelper::ConnectionWatcherState state = Dwc3TestHelper::ConnectionWatcherState::kAbsent;
    dut_.RunInDriverContext(
        [&](Dwc3& drv) { state = Dwc3TestHelper::GetConnectionWatcherState(drv); });
    return state == Dwc3TestHelper::ConnectionWatcherState::kLost;
  });

  EXPECT_EQ(run_stop_set_count->load(), 0u);
  EXPECT_EQ(DCTL::Get().FromValue(Read_DCTL()).RUN_STOP(), 0u);
  dut_.RunInDriverContext(
      [](Dwc3& drv) { EXPECT_FALSE(Dwc3TestHelper::IsPeripheralStarted(drv)); });

  EXPECT_OK(dut_.StopDriver().status_value());
}

TEST_F(UnmanagedTestFixture, StartPeripheralModeRefusesRunStopWhenEp0StartTransferFails) {
  struct ProbeState {
    std::atomic<uint32_t> run_stop_set_count{0};
    std::atomic<uint32_t> csftrst_count{0};
    std::atomic<uint32_t> ep0_start_xfer_count{0};
    std::atomic<uint32_t> last_ep0_cmdtyp{0};
    std::array<std::atomic<uint32_t>, 4> csftrst_at_attempt{};
  };
  auto state = std::make_shared<ProbeState>();

  auto cleanup_dctl = fit::defer([this]() {
    dut_.RunInEnvironmentTypeContext([this](Environment& env) {
      env.reg_region()[DCTL::Get().addr()].SetWriteCallback(
          [this](uint64_t val) { Write_DCTL(static_cast<uint32_t>(val)); });
    });
  });
  auto cleanup_depcmd0 = DeferClearDepcmdCallbacks(0);

  dut_.RunInEnvironmentTypeContext([this, state](Environment& env) {
    env.usb_phy().set_connection_status_observer_called(true);
    env.reg_region()[DCTL::Get().addr()].SetWriteCallback([this, state](uint64_t val) {
      const auto dctl = DCTL::Get().FromValue(static_cast<uint32_t>(val));
      if (dctl.RUN_STOP() == 1) {
        state->run_stop_set_count.fetch_add(1);
      }
      if (dctl.CSFTRST() == 1) {
        state->csftrst_count.fetch_add(1);
      }
      Write_DCTL(static_cast<uint32_t>(val));
    });
    env.reg_region()[DEPCMD::Get(0).addr()].SetWriteCallback([state](uint64_t val) {
      const auto cmd = DEPCMD::Get(0).FromValue(static_cast<uint32_t>(val));
      state->last_ep0_cmdtyp.store(cmd.CMDTYP());
      if (cmd.CMDTYP() == DEPCMD::DEPSTRTXFER) {
        const uint32_t attempt = state->ep0_start_xfer_count.fetch_add(1);
        if (attempt < state->csftrst_at_attempt.size()) {
          state->csftrst_at_attempt[attempt].store(state->csftrst_count.load());
        }
      }
    });
    env.reg_region()[DEPCMD::Get(0).addr()].SetReadCallback([state]() -> uint32_t {
      if (state->last_ep0_cmdtyp.load() == DEPCMD::DEPSTRTXFER) {
        return DEPCMD::Get(0).FromValue(0).set_CMDACT(0).set_CMDSTATUS(1).reg_value();
      }
      return 0;
    });
  });

  ASSERT_OK(StartDriverWithoutPlatformExtension());
  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  // Order 1: PHY connect arrives first, then StartController() triggers
  // StartPeripheralModeWithRetry.
  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    env.usb_phy().completion()->Reset();
    env.usb_phy().TriggerConnection(true);
  });
  dut_.runtime().RunUntilIdle();
  WaitForPhy();
  dut_.runtime().RunUntil([&]() {
    size_t reports = 0;
    dut_.RunInEnvironmentTypeContext(
        [&](Environment& env) { reports = env.usb_phy().connected_reports(); });
    return reports == 1u;
  });

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_OK(dci_service.status_value());
  fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};

  auto start_res = dci->StartController();
  ASSERT_OK(start_res.status());
  ASSERT_TRUE(start_res.value().is_ok());

  dut_.runtime().RunUntil([&]() {
    size_t reports = 0;
    dut_.RunInEnvironmentTypeContext(
        [&](Environment& env) { reports = env.usb_phy().disconnected_reports(); });
    return reports == 1u;
  });
  WaitForPhy();

  EXPECT_EQ(state->run_stop_set_count.load(), 0u);
  EXPECT_EQ(DCTL::Get().FromValue(Read_DCTL()).RUN_STOP(), 0u);
  EXPECT_EQ(state->ep0_start_xfer_count.load(), 2u);
  EXPECT_GT(state->csftrst_at_attempt[1].load(), state->csftrst_at_attempt[0].load());
  dut_.RunInDriverContext([](Dwc3& drv) {
    EXPECT_FALSE(Dwc3TestHelper::GetPowerOn(drv));
    EXPECT_FALSE(Dwc3TestHelper::GetLinkConnected(drv));
    EXPECT_FALSE(Dwc3TestHelper::IsPeripheralStarted(drv));
    EXPECT_EQ(Dwc3TestHelper::GetConnectFailures(drv), 1u);
    EXPECT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::None);
    EXPECT_TRUE(Dwc3TestHelper::IsSharedFifoEmpty(drv));
  });

  // Order 2: With controller_started_ already true, a subsequent TriggerConnection(true) exercises
  // the ApplyConnectStatusChanged(true) -> StartPeripheralModeWithRetry() -> FailConnect() path.
  zx::eventpair lease_client, lease_peer;
  ASSERT_OK(zx::eventpair::create(0, &lease_client, &lease_peer));
  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    env.usb_phy().completion()->Reset();
    env.usb_phy().TriggerConnection(true, std::move(lease_client));
  });
  dut_.runtime().RunUntilIdle();
  WaitForPhy();
  dut_.runtime().RunUntil([&]() {
    size_t reports = 0;
    dut_.RunInEnvironmentTypeContext(
        [&](Environment& env) { reports = env.usb_phy().disconnected_reports(); });
    return reports == 2u;
  });

  EXPECT_EQ(state->run_stop_set_count.load(), 0u);
  EXPECT_EQ(DCTL::Get().FromValue(Read_DCTL()).RUN_STOP(), 0u);
  EXPECT_EQ(state->ep0_start_xfer_count.load(), 4u);
  EXPECT_GT(state->csftrst_at_attempt[3].load(), state->csftrst_at_attempt[2].load());
  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    EXPECT_EQ(env.usb_phy().connected_reports(), 1u);
    EXPECT_EQ(env.usb_phy().disconnected_reports(), 2u);
  });
  dut_.RunInDriverContext([](Dwc3& drv) {
    EXPECT_FALSE(Dwc3TestHelper::GetPowerOn(drv));
    EXPECT_FALSE(Dwc3TestHelper::GetLinkConnected(drv));
    EXPECT_FALSE(Dwc3TestHelper::IsPeripheralStarted(drv));
    EXPECT_FALSE(Dwc3TestHelper::HasConnectionLease(drv));
    EXPECT_EQ(Dwc3TestHelper::GetConnectFailures(drv), 2u);
    EXPECT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::None);
    EXPECT_TRUE(Dwc3TestHelper::IsSharedFifoEmpty(drv));
  });

  zx_signals_t observed = 0;
  EXPECT_OK(lease_peer.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed));
  EXPECT_NE(observed & ZX_EVENTPAIR_PEER_CLOSED, 0u);

  EXPECT_OK(dut_.StopDriver().status_value());
}

TEST_F(UnmanagedTestFixture, StartPeripheralModeRefusesRunStopWhenEp0StartTransferFailsOnConnect) {
  struct ProbeState {
    std::atomic<uint32_t> run_stop_set_count{0};
    std::atomic<uint32_t> csftrst_count{0};
    std::atomic<uint32_t> ep0_start_xfer_count{0};
    std::atomic<uint32_t> last_ep0_cmdtyp{0};
    std::array<std::atomic<uint32_t>, 2> csftrst_at_attempt{};
  };
  auto state = std::make_shared<ProbeState>();

  auto cleanup_dctl = fit::defer([this]() {
    dut_.RunInEnvironmentTypeContext([this](Environment& env) {
      env.reg_region()[DCTL::Get().addr()].SetWriteCallback(
          [this](uint64_t val) { Write_DCTL(static_cast<uint32_t>(val)); });
    });
  });
  auto cleanup_depcmd0 = DeferClearDepcmdCallbacks(0);

  dut_.RunInEnvironmentTypeContext([this, state](Environment& env) {
    env.usb_phy().set_connection_status_observer_called(true);
    env.reg_region()[DCTL::Get().addr()].SetWriteCallback([this, state](uint64_t val) {
      const auto dctl = DCTL::Get().FromValue(static_cast<uint32_t>(val));
      if (dctl.RUN_STOP() == 1) {
        state->run_stop_set_count.fetch_add(1);
      }
      if (dctl.CSFTRST() == 1) {
        state->csftrst_count.fetch_add(1);
      }
      Write_DCTL(static_cast<uint32_t>(val));
    });
    env.reg_region()[DEPCMD::Get(0).addr()].SetWriteCallback([state](uint64_t val) {
      const auto cmd = DEPCMD::Get(0).FromValue(static_cast<uint32_t>(val));
      state->last_ep0_cmdtyp.store(cmd.CMDTYP());
      if (cmd.CMDTYP() == DEPCMD::DEPSTRTXFER) {
        const uint32_t attempt = state->ep0_start_xfer_count.fetch_add(1);
        if (attempt < state->csftrst_at_attempt.size()) {
          state->csftrst_at_attempt[attempt].store(state->csftrst_count.load());
        }
      }
    });
    env.reg_region()[DEPCMD::Get(0).addr()].SetReadCallback([state]() -> uint32_t {
      if (state->last_ep0_cmdtyp.load() == DEPCMD::DEPSTRTXFER) {
        return DEPCMD::Get(0).FromValue(0).set_CMDACT(0).set_CMDSTATUS(1).reg_value();
      }
      return 0;
    });
  });

  ASSERT_OK(StartDriverWithoutPlatformExtension());
  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_OK(dci_service.status_value());
  fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};

  // StartController() first (before any connect notification), then TriggerConnection(true).
  auto start_res = dci->StartController();
  ASSERT_OK(start_res.status());
  ASSERT_TRUE(start_res.value().is_ok());

  EXPECT_EQ(state->ep0_start_xfer_count.load(), 0u);
  EXPECT_EQ(state->run_stop_set_count.load(), 0u);

  zx::eventpair lease_client, lease_peer;
  ASSERT_OK(zx::eventpair::create(0, &lease_client, &lease_peer));
  dut_.RunInEnvironmentTypeContext([&](Environment& env) {
    env.usb_phy().completion()->Reset();
    env.usb_phy().TriggerConnection(true, std::move(lease_client));
  });
  dut_.runtime().RunUntilIdle();
  WaitForPhy();
  dut_.runtime().RunUntil([&]() {
    size_t reports = 0;
    dut_.RunInEnvironmentTypeContext(
        [&](Environment& env) { reports = env.usb_phy().disconnected_reports(); });
    return reports == 1u;
  });

  EXPECT_EQ(state->run_stop_set_count.load(), 0u);
  EXPECT_EQ(DCTL::Get().FromValue(Read_DCTL()).RUN_STOP(), 0u);
  EXPECT_EQ(state->ep0_start_xfer_count.load(), 2u);
  EXPECT_GT(state->csftrst_at_attempt[1].load(), state->csftrst_at_attempt[0].load());
  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    EXPECT_EQ(env.usb_phy().connected_reports(), 0u);
    EXPECT_EQ(env.usb_phy().disconnected_reports(), 1u);
  });
  dut_.RunInDriverContext([](Dwc3& drv) {
    EXPECT_FALSE(Dwc3TestHelper::GetPowerOn(drv));
    EXPECT_FALSE(Dwc3TestHelper::GetLinkConnected(drv));
    EXPECT_FALSE(Dwc3TestHelper::IsPeripheralStarted(drv));
    EXPECT_FALSE(Dwc3TestHelper::HasConnectionLease(drv));
    EXPECT_EQ(Dwc3TestHelper::GetConnectFailures(drv), 1u);
    EXPECT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::None);
    EXPECT_TRUE(Dwc3TestHelper::IsSharedFifoEmpty(drv));
  });

  zx_signals_t observed = 0;
  EXPECT_OK(lease_peer.wait_one(ZX_EVENTPAIR_PEER_CLOSED, zx::time::infinite(), &observed));
  EXPECT_NE(observed & ZX_EVENTPAIR_PEER_CLOSED, 0u);

  EXPECT_OK(dut_.StopDriver().status_value());
}

TEST_F(UnmanagedTestFixture, StartPeripheralModeSucceedsOnRetryAfterTransientEp0Failure) {
  struct ProbeState {
    std::atomic<uint32_t> run_stop_set_count{0};
    std::atomic<uint32_t> csftrst_count{0};
    std::atomic<uint32_t> ep0_start_xfer_count{0};
    std::atomic<bool> fail_current_cmd{false};
  };
  auto state = std::make_shared<ProbeState>();

  auto cleanup_dctl = fit::defer([this]() {
    dut_.RunInEnvironmentTypeContext([this](Environment& env) {
      env.reg_region()[DCTL::Get().addr()].SetWriteCallback(
          [this](uint64_t val) { Write_DCTL(static_cast<uint32_t>(val)); });
    });
  });
  auto cleanup_depcmd0 = DeferClearDepcmdCallbacks(0);

  dut_.RunInEnvironmentTypeContext([this, state](Environment& env) {
    env.usb_phy().set_connection_status_observer_called(true);
    env.reg_region()[DCTL::Get().addr()].SetWriteCallback([this, state](uint64_t val) {
      const auto dctl = DCTL::Get().FromValue(static_cast<uint32_t>(val));
      if (dctl.RUN_STOP() == 1) {
        state->run_stop_set_count.fetch_add(1);
      }
      if (dctl.CSFTRST() == 1) {
        state->csftrst_count.fetch_add(1);
      }
      Write_DCTL(static_cast<uint32_t>(val));
    });
    env.reg_region()[DEPCMD::Get(0).addr()].SetWriteCallback([state](uint64_t val) {
      const auto cmd = DEPCMD::Get(0).FromValue(static_cast<uint32_t>(val));
      if (cmd.CMDTYP() == DEPCMD::DEPSTRTXFER) {
        const uint32_t attempt = state->ep0_start_xfer_count.fetch_add(1);
        // Fail only the first DEPSTRTXFER attempt; allow the retry to succeed.
        state->fail_current_cmd.store(attempt == 0);
      } else {
        state->fail_current_cmd.store(false);
      }
    });
    env.reg_region()[DEPCMD::Get(0).addr()].SetReadCallback([state]() -> uint32_t {
      if (state->fail_current_cmd.load()) {
        return DEPCMD::Get(0).FromValue(0).set_CMDACT(0).set_CMDSTATUS(1).reg_value();
      }
      return 0;
    });
  });

  ASSERT_OK(StartDriverWithoutPlatformExtension());
  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_OK(dci_service.status_value());
  fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};

  auto start_res = dci->StartController();
  ASSERT_OK(start_res.status());
  ASSERT_TRUE(start_res.value().is_ok());

  const uint32_t csftrst_before_connect = state->csftrst_count.load();

  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    env.usb_phy().completion()->Reset();
    env.usb_phy().TriggerConnection(true);
  });
  dut_.runtime().RunUntilIdle();
  WaitForPhy();
  dut_.runtime().RunUntil([&]() {
    size_t reports = 0;
    dut_.RunInEnvironmentTypeContext(
        [&](Environment& env) { reports = env.usb_phy().connected_reports(); });
    return reports == 1u;
  });

  EXPECT_EQ(state->ep0_start_xfer_count.load(), 2u);
  EXPECT_EQ(state->csftrst_count.load(), csftrst_before_connect + 1u);
  EXPECT_EQ(state->run_stop_set_count.load(), 1u);
  EXPECT_EQ(DCTL::Get().FromValue(Read_DCTL()).RUN_STOP(), 1u);
  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    EXPECT_EQ(env.usb_phy().connected_reports(), 1u);
    EXPECT_EQ(env.usb_phy().disconnected_reports(), 0u);
  });
  dut_.RunInDriverContext([](Dwc3& drv) {
    EXPECT_TRUE(Dwc3TestHelper::GetPowerOn(drv));
    EXPECT_TRUE(Dwc3TestHelper::GetLinkConnected(drv));
    EXPECT_TRUE(Dwc3TestHelper::IsPeripheralStarted(drv));
    EXPECT_EQ(Dwc3TestHelper::GetConnectFailures(drv), 0u);
    EXPECT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::Setup);
    EXPECT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 0),
              Dwc3TestHelper::TransferState::kStartingSingle);
    EXPECT_EQ(Dwc3TestHelper::GetEpQueuedTrbs(drv, 0), 1u);
  });

  EXPECT_OK(dut_.StopDriver().status_value());
}

TEST_F(UnmanagedTestFixture, StartPeripheralModeRefusesRunStopWhenEp0ConfigFails) {
  struct ProbeState {
    std::atomic<uint32_t> run_stop_set_count{0};
    std::atomic<uint32_t> csftrst_count{0};
    std::atomic<uint32_t> ep0_start_xfer_count{0};
    std::atomic<uint32_t> ep1_depcfg_count{0};
    std::atomic<uint32_t> last_ep1_cmdtyp{0};
    std::array<std::atomic<uint32_t>, 2> csftrst_at_attempt{};
  };
  auto state = std::make_shared<ProbeState>();

  auto cleanup_dctl = fit::defer([this]() {
    dut_.RunInEnvironmentTypeContext([this](Environment& env) {
      env.reg_region()[DCTL::Get().addr()].SetWriteCallback(
          [this](uint64_t val) { Write_DCTL(static_cast<uint32_t>(val)); });
    });
  });
  auto cleanup_depcmd0 = DeferClearDepcmdCallbacks(0);
  auto cleanup_depcmd1 = DeferClearDepcmdCallbacks(1);

  dut_.RunInEnvironmentTypeContext([this, state](Environment& env) {
    env.usb_phy().set_connection_status_observer_called(true);
    env.reg_region()[DCTL::Get().addr()].SetWriteCallback([this, state](uint64_t val) {
      const auto dctl = DCTL::Get().FromValue(static_cast<uint32_t>(val));
      if (dctl.RUN_STOP() == 1) {
        state->run_stop_set_count.fetch_add(1);
      }
      if (dctl.CSFTRST() == 1) {
        state->csftrst_count.fetch_add(1);
      }
      Write_DCTL(static_cast<uint32_t>(val));
    });
    env.reg_region()[DEPCMD::Get(0).addr()].SetReadCallback([]() -> uint32_t { return 0; });
    env.reg_region()[DEPCMD::Get(0).addr()].SetWriteCallback([state](uint64_t val) {
      if (DEPCMD::Get(0).FromValue(static_cast<uint32_t>(val)).CMDTYP() == DEPCMD::DEPSTRTXFER) {
        state->ep0_start_xfer_count.fetch_add(1);
      }
    });
    env.reg_region()[DEPCMD::Get(1).addr()].SetWriteCallback([state](uint64_t val) {
      const auto cmd = DEPCMD::Get(1).FromValue(static_cast<uint32_t>(val));
      state->last_ep1_cmdtyp.store(cmd.CMDTYP());
      if (cmd.CMDTYP() == DEPCMD::DEPCFG) {
        const uint32_t attempt = state->ep1_depcfg_count.fetch_add(1);
        if (attempt < state->csftrst_at_attempt.size()) {
          state->csftrst_at_attempt[attempt].store(state->csftrst_count.load());
        }
      }
    });
    env.reg_region()[DEPCMD::Get(1).addr()].SetReadCallback([state]() -> uint32_t {
      if (state->last_ep1_cmdtyp.load() == DEPCMD::DEPCFG) {
        return DEPCMD::Get(1).FromValue(0).set_CMDACT(0).set_CMDSTATUS(1).reg_value();
      }
      return 0;
    });
  });

  ASSERT_OK(StartDriverWithoutPlatformExtension());
  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_OK(dci_service.status_value());
  fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};

  auto start_res = dci->StartController();
  ASSERT_OK(start_res.status());
  ASSERT_TRUE(start_res.value().is_ok());

  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    env.usb_phy().completion()->Reset();
    env.usb_phy().TriggerConnection(true);
  });
  dut_.runtime().RunUntilIdle();
  WaitForPhy();
  dut_.runtime().RunUntil([&]() {
    size_t reports = 0;
    dut_.RunInEnvironmentTypeContext(
        [&](Environment& env) { reports = env.usb_phy().disconnected_reports(); });
    return reports == 1u;
  });

  EXPECT_EQ(state->run_stop_set_count.load(), 0u);
  EXPECT_EQ(DCTL::Get().FromValue(Read_DCTL()).RUN_STOP(), 0u);
  EXPECT_EQ(state->ep1_depcfg_count.load(), 2u);
  EXPECT_EQ(state->ep0_start_xfer_count.load(), 0u);
  EXPECT_GT(state->csftrst_at_attempt[1].load(), state->csftrst_at_attempt[0].load());
  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    EXPECT_EQ(env.usb_phy().connected_reports(), 0u);
    EXPECT_EQ(env.usb_phy().disconnected_reports(), 1u);
  });
  dut_.RunInDriverContext([](Dwc3& drv) {
    EXPECT_FALSE(Dwc3TestHelper::GetPowerOn(drv));
    EXPECT_FALSE(Dwc3TestHelper::GetLinkConnected(drv));
    EXPECT_FALSE(Dwc3TestHelper::IsPeripheralStarted(drv));
    EXPECT_EQ(Dwc3TestHelper::GetConnectFailures(drv), 1u);
    EXPECT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::None);
    EXPECT_FALSE(Dwc3TestHelper::IsEpEnabled(drv, 0));
    EXPECT_FALSE(Dwc3TestHelper::IsEpEnabled(drv, 1));
  });

  EXPECT_OK(dut_.StopDriver().status_value());
}

TEST_F(UnmanagedTestFixture, StartControllerFailureOrder1NotifiesDciAndNoWatcherReturnsError) {
  auto last_ep0_cmdtyp = std::make_shared<std::atomic<uint32_t>>(0);
  auto cleanup_depcmd0 = DeferClearDepcmdCallbacks(0);

  dut_.RunInEnvironmentTypeContext([last_ep0_cmdtyp](Environment& env) {
    env.usb_phy().set_connection_status_observer_called(true);
    env.reg_region()[DEPCMD::Get(0).addr()].SetWriteCallback([last_ep0_cmdtyp](uint64_t val) {
      last_ep0_cmdtyp->store(DEPCMD::Get(0).FromValue(static_cast<uint32_t>(val)).CMDTYP());
    });
    env.reg_region()[DEPCMD::Get(0).addr()].SetReadCallback([last_ep0_cmdtyp]() -> uint32_t {
      if (last_ep0_cmdtyp->load() == DEPCMD::DEPSTRTXFER) {
        return DEPCMD::Get(0).FromValue(0).set_CMDACT(0).set_CMDSTATUS(1).reg_value();
      }
      return 0;
    });
  });

  ASSERT_OK(StartDriverWithoutPlatformExtension());
  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  FakeUsbDciInterface fake_dci;
  auto set_connected_true_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto set_connected_false_count = std::make_shared<std::atomic<uint32_t>>(0);
  fake_dci.SetSetConnectedCallback(
      [set_connected_true_count, set_connected_false_count](bool connected) {
        if (connected) {
          set_connected_true_count->fetch_add(1);
        } else {
          set_connected_false_count->fetch_add(1);
        }
      });

  auto dci_intf_eps = fidl::CreateEndpoints<fuchsia_hardware_usb_dci::UsbDciInterface>();
  ASSERT_OK(dci_intf_eps.status_value());
  std::optional<fidl::ServerBindingRef<fuchsia_hardware_usb_dci::UsbDciInterface>> binding;
  auto unbind_dci = fit::defer([&]() {
    if (binding.has_value()) {
      dut_.RunInDriverContext([&](Dwc3&) { binding->Unbind(); });
      dut_.runtime().RunUntilIdle();
    }
  });
  dut_.RunInDriverContext([&](Dwc3& drv) {
    binding = fidl::BindServer(fdf::Dispatcher::GetCurrent()->async_dispatcher(),
                               std::move(dci_intf_eps->server), &fake_dci);
    Dwc3TestHelper::BindDciInterface(drv, std::move(dci_intf_eps->client));
  });

  // Order 1: connect arrives first (sending SetConnected(true)), then StartController() fails
  // and must call FailConnect(), which notifies SetConnected(false) and kNotAttached.
  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    env.usb_phy().completion()->Reset();
    env.usb_phy().TriggerConnection(true);
  });
  dut_.runtime().RunUntilIdle();
  WaitForPhy();
  dut_.runtime().RunUntil([&]() { return set_connected_true_count->load() == 1u; });

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_OK(dci_service.status_value());
  fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};

  auto start_res = dci->StartController();
  ASSERT_OK(start_res.status());
  ASSERT_TRUE(start_res.value().is_ok());

  dut_.runtime().RunUntil([&]() { return set_connected_false_count->load() == 1u; });
  dut_.RunInDriverContext([](Dwc3& drv) {
    EXPECT_FALSE(Dwc3TestHelper::GetPowerOn(drv));
    EXPECT_EQ(Dwc3TestHelper::GetDeviceState(drv),
              fuchsia_hardware_usb_policy::wire::DeviceState::kNotAttached);
  });

  // Without a ConnectionWatcher, StartController() failure must return zx::error without setting
  // power_on_ = false.
  dut_.RunInDriverContext([](Dwc3& drv) {
    Dwc3TestHelper::ResetConnectionWatcher(drv);
    Dwc3TestHelper::SetPowerOn(drv, true);
    Dwc3TestHelper::SetControllerStarted(drv, false);
  });

  auto no_watcher_res = dci->StartController();
  ASSERT_OK(no_watcher_res.status());
  ASSERT_TRUE(no_watcher_res.value().is_error());
  EXPECT_EQ(no_watcher_res.value().error_value(), ZX_ERR_NO_RESOURCES);
  dut_.RunInDriverContext([](Dwc3& drv) {
    EXPECT_TRUE(Dwc3TestHelper::GetPowerOn(drv));
    EXPECT_FALSE(Dwc3TestHelper::GetControllerStarted(drv));
    EXPECT_FALSE(Dwc3TestHelper::IsPeripheralStarted(drv));
    EXPECT_EQ(Dwc3TestHelper::GetConnectFailures(drv), 2u);
  });

  unbind_dci.call();
  EXPECT_OK(dut_.StopDriver().status_value());
}

TEST_F(UnmanagedTestFixture, ConnectionWatcherFallbackStartFailureRefusesRunStop) {
  auto run_stop_set_count = std::make_shared<std::atomic<uint32_t>>(0);
  auto last_ep0_cmdtyp = std::make_shared<std::atomic<uint32_t>>(0);

  auto cleanup_dctl = fit::defer([this]() {
    dut_.RunInEnvironmentTypeContext([this](Environment& env) {
      env.reg_region()[DCTL::Get().addr()].SetWriteCallback(
          [this](uint64_t val) { Write_DCTL(static_cast<uint32_t>(val)); });
    });
  });
  auto cleanup_depcmd0 = DeferClearDepcmdCallbacks(0);

  dut_.RunInEnvironmentTypeContext([this, run_stop_set_count, last_ep0_cmdtyp](Environment& env) {
    env.usb_phy().set_connection_status_observer_called(true);
    env.reg_region()[DCTL::Get().addr()].SetWriteCallback([this, run_stop_set_count](uint64_t val) {
      if (DCTL::Get().FromValue(static_cast<uint32_t>(val)).RUN_STOP() == 1) {
        run_stop_set_count->fetch_add(1);
      }
      Write_DCTL(static_cast<uint32_t>(val));
    });
    env.reg_region()[DEPCMD::Get(0).addr()].SetWriteCallback([last_ep0_cmdtyp](uint64_t val) {
      last_ep0_cmdtyp->store(DEPCMD::Get(0).FromValue(static_cast<uint32_t>(val)).CMDTYP());
    });
    env.reg_region()[DEPCMD::Get(0).addr()].SetReadCallback([last_ep0_cmdtyp]() -> uint32_t {
      if (last_ep0_cmdtyp->load() == DEPCMD::DEPSTRTXFER) {
        return DEPCMD::Get(0).FromValue(0).set_CMDACT(0).set_CMDSTATUS(1).reg_value();
      }
      return 0;
    });
  });

  ASSERT_OK(StartDriverWithoutPlatformExtension());
  dut_.runtime().RunUntilIdle();
  WaitForPhy();

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_OK(dci_service.status_value());
  fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};

  auto start_res = dci->StartController();
  ASSERT_OK(start_res.status());
  ASSERT_TRUE(start_res.value().is_ok());

  // Initial probe PEER_CLOSED transitions kProbing -> kAbsent and retries StartPeripheralMode().
  // Because EP0 DEPSTRTXFER keeps failing, DCTL.RUN_STOP must remain 0, controller_started_ must
  // be cleared, power_on_ must stay true (no watcher to power back up), and a connect failure must
  // be recorded.
  dut_.RunInEnvironmentTypeContext([](Environment& env) {
    env.usb_phy().set_expect_connection_status_observer_call(false);
    env.usb_phy().CloseConnectionWatcherBindings();
  });
  dut_.runtime().RunUntil([&]() {
    uint64_t failures = 0;
    dut_.RunInDriverContext([&](Dwc3& drv) { failures = Dwc3TestHelper::GetConnectFailures(drv); });
    return failures == 1u;
  });

  EXPECT_EQ(run_stop_set_count->load(), 0u);
  EXPECT_EQ(DCTL::Get().FromValue(Read_DCTL()).RUN_STOP(), 0u);
  dut_.RunInDriverContext([](Dwc3& drv) {
    EXPECT_EQ(Dwc3TestHelper::GetConnectionWatcherState(drv),
              Dwc3TestHelper::ConnectionWatcherState::kAbsent);
    EXPECT_TRUE(Dwc3TestHelper::GetPowerOn(drv));
    EXPECT_FALSE(Dwc3TestHelper::GetControllerStarted(drv));
    EXPECT_FALSE(Dwc3TestHelper::IsPeripheralStarted(drv));
  });

  EXPECT_OK(dut_.StopDriver().status_value());
}

class IoCoherentDmaConfigTest
    : public TestFixture<false, testing::TestWithParam<std::optional<bool>>> {};

TEST_P(IoCoherentDmaConfigTest, BufferAndRingCacheModes) {
  const std::optional<bool> configured_io_coherent_dma = GetParam();
  const bool io_coherent_dma = configured_io_coherent_dma.value_or(false);
  dut_.RunInEnvironmentTypeContext([configured_io_coherent_dma](Environment& env) {
    if (configured_io_coherent_dma.has_value()) {
      env.SetIoCoherentDma(*configured_io_coherent_dma);
    }
    env.reg_region()[GHWPARAMS0::Get().addr()].SetReadCallback([]() -> uint32_t {
      return GHWPARAMS0::Get().FromValue(0).set_DWC_USB31_MDWIDTH(2).reg_value();
    });
    env.reg_region()[GRXFIFOSIZ::Get(0).addr()].SetReadCallback(
        []() -> uint32_t { return GRXFIFOSIZ::Get(0).FromValue(0).set_RXFDEP(32).reg_value(); });
  });
  ASSERT_OK(dut_.StartDriverWithCustomStartArgs([](fdf::DriverStartArgs& args) {
    dwc3_config::Config cfg;
    cfg.enable_suspend() = false;
    cfg.bypass_platform_extension() = true;
    args.config(cfg.ToVmo());
  }));
  auto stop_driver = fit::defer([&]() { EXPECT_OK(dut_.StopDriver().status_value()); });
  dut_.runtime().RunUntilIdle();
  TriggerConnectionPlugIn(fdescriptor::UsbSpeed::kHigh);

  auto dci_service = dut_.Connect<fuchsia_hardware_usb_dci::UsbDciService::Device>();
  ASSERT_OK(dci_service.status_value());
  fidl::WireSyncClient<fuchsia_hardware_usb_dci::UsbDci> dci{std::move(*dci_service)};
  auto start_res = dci->StartController();
  ASSERT_OK(start_res.status());
  ASSERT_TRUE(start_res.value().is_ok());

  fdescriptor::wire::UsbEndpointDescriptor bulk_desc{};
  bulk_desc.b_endpoint_address = 0x01;  // Bulk OUT -> physical EP 2
  bulk_desc.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kBulk);
  bulk_desc.w_max_packet_size = 512;
  bulk_desc.b_interval = 0;
  auto bulk_res = dci->ConfigureEndpoint(bulk_desc, {});
  ASSERT_OK(bulk_res.status());
  ASSERT_TRUE(bulk_res.value().is_ok())
      << "ConfigureEndpoint(bulk) failed: " << zx_status_get_string(bulk_res.value().error_value());

  fdescriptor::wire::UsbEndpointDescriptor intr_desc{};
  intr_desc.b_endpoint_address = 0x02;  // Interrupt OUT -> physical EP 4
  intr_desc.bm_attributes = fidl::ToUnderlying(fdescriptor::EndpointType::kInterrupt);
  intr_desc.w_max_packet_size = 64;
  intr_desc.b_interval = 1;
  auto intr_res = dci->ConfigureEndpoint(intr_desc, {});
  ASSERT_OK(intr_res.status());
  ASSERT_TRUE(intr_res.value().is_ok())
      << "ConfigureEndpoint(intr) failed: " << zx_status_get_string(intr_res.value().error_value());

  dut_.RunInDriverContext([io_coherent_dma](Dwc3& drv) {
    const DmaCacheMode expected_cached_mode =
        io_coherent_dma ? DmaCacheMode::kCachedCoherent : DmaCacheMode::kCachedNonCoherent;
    const DmaCacheMode expected_bulk_mode =
        io_coherent_dma ? DmaCacheMode::kCachedCoherent : DmaCacheMode::kUncached;

    EXPECT_EQ(drv.io_coherent_dma(), io_coherent_dma);
    EXPECT_EQ(
        Dwc3TestHelper::GetEp0BufferCacheOptions(drv),
        io_coherent_dma ? dma_buffer::CacheOptions::kEnabled : dma_buffer::CacheOptions::kDisabled);
    EXPECT_EQ(Dwc3TestHelper::GetEventFifoCacheMode(drv), expected_cached_mode);
    EXPECT_EQ(Dwc3TestHelper::GetEp0FifoCacheMode(drv), expected_cached_mode);
    EXPECT_EQ(Dwc3TestHelper::GetUserEpFifoCacheMode(drv, 2), expected_bulk_mode);
    EXPECT_EQ(Dwc3TestHelper::GetUserEpFifoCacheMode(drv, 4), expected_cached_mode);

    auto hierarchy = fpromise::run_single_threaded(
                         inspect::ReadFromInspector(Dwc3TestHelper::RecordMetrics(drv)))
                         .take_value();
    const auto* prop = hierarchy.node().get_property<inspect::BoolPropertyValue>("io_coherent_dma");
    ASSERT_NE(prop, nullptr);
    EXPECT_EQ(prop->value(), io_coherent_dma);
  });
}

INSTANTIATE_TEST_SUITE_P(IoCoherentDmaCases, IoCoherentDmaConfigTest,
                         testing::Values(std::optional<bool>{std::nullopt},
                                         std::optional<bool>{false}, std::optional<bool>{true}),
                         [](const testing::TestParamInfo<std::optional<bool>>& info) {
                           if (!info.param.has_value()) {
                             return "DefaultOmitted";
                           }
                           return *info.param ? "ExplicitTrue" : "ExplicitFalse";
                         });

TEST_F(UnmanagedTestFixture, IoCoherentDmaEp0AndEventsRuntimePaths) {
  dut_.RunInEnvironmentTypeContext([](Environment& env) { env.SetIoCoherentDma(true); });
  SetUpAndPowerOnDriver();
  auto teardown = fit::defer([&]() { TearDownAndPowerOffDriver(); });

  auto dci = ConnectController();
  auto start_res = dci->StartController();
  ASSERT_TRUE(start_res.is_ok());

  auto pending_event_bytes = std::make_shared<std::atomic<uint32_t>>(0);
  auto acked_event_bytes = std::make_shared<std::atomic<uint32_t>>(0);

  dut_.RunInEnvironmentTypeContext([pending_event_bytes, acked_event_bytes](Environment& env) {
    env.reg_region()[GEVNTCOUNT::Get(0).addr()].SetReadCallback(
        [pending_event_bytes]() -> uint32_t { return pending_event_bytes->load(); });
    env.reg_region()[GEVNTCOUNT::Get(0).addr()].SetWriteCallback(
        [pending_event_bytes, acked_event_bytes](uint64_t val_raw) {
          const uint32_t cleared =
              GEVNTCOUNT::Get(0).FromValue(static_cast<uint32_t>(val_raw)).EVNTCOUNT();
          acked_event_bytes->fetch_add(cleared);
          const uint32_t cur = pending_event_bytes->load();
          pending_event_bytes->store(cur >= cleared ? cur - cleared : 0);
        });
  });

  // 1. Exercise coherent event_fifo_ draining through HandleIrq().
  dut_.RunInDriverContext([&](Dwc3& drv) {
    ASSERT_TRUE(drv.io_coherent_dma());
    ASSERT_EQ(Dwc3TestHelper::GetEventFifoCacheMode(drv), DmaCacheMode::kCachedCoherent);
    Dwc3TestHelper::PushEventToEventFifo(
        drv, Dwc3TestHelper::MakeDepCmdCmpltEvent(/*ep_num=*/0, DEPCMD::DEPSTRTXFER,
                                                  /*status=*/0, /*rsrc_id=*/3));
    pending_event_bytes->store(sizeof(uint32_t));
    Dwc3TestHelper::HandleIrq(drv);
    EXPECT_EQ(acked_event_bytes->load(), sizeof(uint32_t));
    EXPECT_EQ(Dwc3TestHelper::GetEpRsrcId(drv, 0), 3u);
    EXPECT_EQ(Dwc3TestHelper::GetEpTransferState(drv, 0),
              Dwc3TestHelper::TransferState::kActiveSingle);
  });
  ASSERT_FALSE(HasFatalFailure());

  // 2. Exercise coherent EP0 3-stage Control-OUT (SETUP + DataOut memcpy/barrier paths).
  FakeUsbDciInterface fake_dci;
  fdescriptor::wire::UsbSetup received_setup{};
  std::vector<uint8_t> received_out_payload;
  bool out_control_seen = false;
  bool in_control_seen = false;
  fake_dci.SetControlCallback(
      [&](fdescriptor::wire::UsbSetup setup, cpp20::span<const uint8_t> data) {
        received_setup = setup;
        received_out_payload.assign(data.begin(), data.end());
        out_control_seen = true;
      });
  auto unbind_dci = BindDciInterfaceOnForeground(&fake_dci);

  const std::vector<uint8_t> out_bytes = {0xDE, 0xAD, 0xBE, 0xEF};
  dut_.RunInDriverContext([&](Dwc3& drv) {
    const auto out_setup =
        MakeSetupPacket(fdescriptor::EndpointDirection::kOut | fdescriptor::RequestType::kVendor |
                            fdescriptor::RequestRecipient::kDevice,
                        0x42, 0x1234, 0x0001, static_cast<uint16_t>(out_bytes.size()));
    Dwc3TestHelper::SimulateSetupReceived(drv, out_setup);
    ASSERT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::DataOut);

    Dwc3TestHelper::WriteEp0Buffer(drv, out_bytes.data(), 0, out_bytes.size());
    Dwc3TestHelper::SimulateDataOutPhase(drv, static_cast<uint32_t>(out_bytes.size()));
  });
  ASSERT_FALSE(HasFatalFailure());

  dut_.runtime().RunUntil([&]() { return out_control_seen; });
  dut_.runtime().RunUntil([&]() {
    return dut_.RunInDriverContext<bool>([](Dwc3& drv) {
      return Dwc3TestHelper::GetEp0State(drv) == Dwc3TestHelper::State::WaitHost;
    });
  });
  EXPECT_EQ(received_setup.b_request, 0x42u);
  EXPECT_EQ(received_setup.w_value, 0x1234u);
  EXPECT_EQ(received_setup.w_index, 0x0001u);
  EXPECT_EQ(received_setup.w_length, out_bytes.size());
  EXPECT_EQ(received_out_payload, out_bytes);

  // 3. Exercise coherent EP0 3-stage Control-IN (SETUP + DataIn memcpy path).
  const std::vector<uint8_t> in_bytes = {0x11, 0x22, 0x33, 0x44, 0x55, 0x66};
  fake_dci.SetReadData(in_bytes);
  fake_dci.SetControlCallback(
      [&](fdescriptor::wire::UsbSetup, cpp20::span<const uint8_t>) { in_control_seen = true; });
  dut_.RunInDriverContext([&](Dwc3& drv) {
    ASSERT_OK(Dwc3TestHelper::Ep0QueueSetup(drv));
    const auto in_setup =
        MakeSetupPacket(fdescriptor::EndpointDirection::kIn | fdescriptor::RequestType::kVendor |
                            fdescriptor::RequestRecipient::kDevice,
                        0x55, 0x0002, 0x0000, static_cast<uint16_t>(in_bytes.size()));
    Dwc3TestHelper::SimulateSetupReceived(drv, in_setup);
    ASSERT_EQ(Dwc3TestHelper::GetEp0State(drv), Dwc3TestHelper::State::DataIn);
  });
  ASSERT_FALSE(HasFatalFailure());

  dut_.runtime().RunUntil([&]() {
    return in_control_seen && dut_.RunInDriverContext<bool>([&](Dwc3& drv) {
      return !Dwc3TestHelper::IsFifoEmpty(drv) &&
             Dwc3TestHelper::GetEp0CurTransferLen(drv) == in_bytes.size();
    });
  });

  std::vector<uint8_t> actual_in_bytes(in_bytes.size(), 0);
  dut_.RunInDriverContext([&](Dwc3& drv) {
    Dwc3TestHelper::ReadEp0Buffer(drv, actual_in_bytes.data(), 0, actual_in_bytes.size());
  });
  EXPECT_EQ(actual_in_bytes, in_bytes);

  // 4. Exercise coherent event_fifo_ draining through StopEvents().
  dut_.RunInDriverContext([&](Dwc3& drv) {
    const uint32_t prev_acked = acked_event_bytes->load();
    Dwc3TestHelper::PushEventToEventFifo(
        drv, Dwc3TestHelper::MakeDepCmdCmpltEvent(/*ep_num=*/0, DEPCMD::DEPSTRTXFER,
                                                  /*status=*/0, /*rsrc_id=*/4));
    pending_event_bytes->store(sizeof(uint32_t));
    Dwc3TestHelper::StopEvents(drv);
    EXPECT_EQ(acked_event_bytes->load(), prev_acked + sizeof(uint32_t));
    EXPECT_EQ(pending_event_bytes->load(), 0u);
  });
}

}  // namespace dwc3
