// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/graphics/display/drivers/amlogic-display/clock.h"

#include <fidl/fuchsia.hardware.gpio/cpp/wire.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/device-protocol/display-panel.h>
#include <lib/driver/mmio/cpp/mmio-buffer.h>
#include <lib/driver/mmio/testing/cpp/test-helper.h>
#include <lib/driver/testing/cpp/scoped_global_logger.h>
#include <lib/fake-registers/fake-registers.h>
#include <lib/zx/result.h>
#include <zircon/assert.h>

#include <cstdint>
#include <memory>
#include <vector>

#include <gtest/gtest.h>
#include <soc/aml-common/aml-registers.h>

#include "src/graphics/display/drivers/amlogic-display/clock-regs.h"
#include "src/graphics/display/drivers/amlogic-display/dsi-host.h"
#include "src/graphics/display/drivers/amlogic-display/dsi.h"
#include "src/graphics/display/drivers/amlogic-display/hdmi-host.h"
#include "src/graphics/display/drivers/amlogic-display/hdmi-transmitter.h"
#include "src/graphics/display/drivers/amlogic-display/hhi-regs.h"
#include "src/graphics/display/drivers/amlogic-display/lcd.h"
#include "src/graphics/display/drivers/amlogic-display/mipi-phy.h"
#include "src/graphics/display/drivers/amlogic-display/panel-config.h"
#include "src/graphics/display/drivers/amlogic-display/pll-regs.h"
#include "src/graphics/display/drivers/amlogic-display/power-regs.h"
#include "src/graphics/display/drivers/amlogic-display/vpu.h"
#include "src/graphics/display/lib/designware-dsi/dsi-host-controller.h"
#include "src/graphics/display/lib/designware-hdmi/hdmi-transmitter-controller.h"
#include "src/lib/testing/predicates/status.h"

namespace amlogic_display {

namespace {

// All the PanelConfig pointers are non-null in the returned array.
const std::vector<const PanelConfig*> kPanelConfigsForTesting = [] {
  std::vector<const PanelConfig*> panel_configs;
  const display::PanelType kPanelIds[] = {
      display::PanelType::kBoeTv070wsmFitipowerJd9364Astro,
      display::PanelType::kInnoluxP070acbFitipowerJd9364,
      display::PanelType::kInnoluxP101dezFitipowerJd9364,
      display::PanelType::kBoeTv101wxmFitipowerJd9364,
      display::PanelType::kKdKd070d82FitipowerJd9364,
      display::PanelType::kBoeTv070wsmFitipowerJd9364Nelson,
  };
  for (const display::PanelType panel : kPanelIds) {
    const PanelConfig* panel_config = GetPanelConfig(panel);
    ZX_ASSERT(panel_config != nullptr);
    panel_configs.push_back(panel_config);
  }
  return panel_configs;
}();

class AmlogicDisplayClockTest : public ::testing::Test {
 private:
  fdf_testing::ScopedGlobalLogger logger_;
};

// For now, simply test that timing calculations don't segfault.
TEST_F(AmlogicDisplayClockTest, PanelTiming) {
  for (const PanelConfig* panel_config : kPanelConfigsForTesting) {
    ASSERT_NE(panel_config, nullptr);
    SCOPED_TRACE(::testing::Message() << panel_config->name);
    Clock::CalculateLcdTiming(panel_config->display_timing);
  }
}

TEST_F(AmlogicDisplayClockTest, PllTiming_ValidMode) {
  for (const PanelConfig* panel_config : kPanelConfigsForTesting) {
    ASSERT_NE(panel_config, nullptr);
    SCOPED_TRACE(::testing::Message() << panel_config->name);
    zx::result<HdmiPllConfigForMipiDsi> pll_r =
        Clock::GenerateHPLL(panel_config->display_timing.pixel_clock_frequency_hz,
                            panel_config->maximum_per_data_lane_bit_per_second());
    EXPECT_OK(pll_r);
  }
}

// The LCD vendor-provided display settings hardcode the HDMI PLL / DSI
// clock ratio while the settings below requires the clock ratios to be
// calculated automatically.
//
// The following tests ensure that the calculated clock ratios match the
// hardcoded values removed in Ie2c4721b14a92977ef31dd2951dc4cac207cb60e.

class PllTimingHdmiPllClockRatioCalculatedCorrectly : public ::testing::Test {
 private:
  fdf_testing::ScopedGlobalLogger logger_;
};

TEST_F(PllTimingHdmiPllClockRatioCalculatedCorrectly, BoeTv070wsmFitipowerJd9364Astro) {
  const PanelConfig* panel_config =
      GetPanelConfig(display::PanelType::kBoeTv070wsmFitipowerJd9364Astro);
  ASSERT_NE(panel_config, nullptr);
  zx::result<HdmiPllConfigForMipiDsi> pll_config =
      Clock::GenerateHPLL(panel_config->display_timing.pixel_clock_frequency_hz,
                          panel_config->maximum_per_data_lane_bit_per_second());
  static constexpr int kExpectedHdmiPllClockRatio = 8;
  EXPECT_OK(pll_config);
  EXPECT_EQ(kExpectedHdmiPllClockRatio, static_cast<int>(pll_config->clock_factor));
}

TEST_F(PllTimingHdmiPllClockRatioCalculatedCorrectly, InnoluxP070acbFitipowerJd9364) {
  const PanelConfig* panel_config =
      GetPanelConfig(display::PanelType::kInnoluxP070acbFitipowerJd9364);
  ASSERT_NE(panel_config, nullptr);
  zx::result<HdmiPllConfigForMipiDsi> pll_config =
      Clock::GenerateHPLL(panel_config->display_timing.pixel_clock_frequency_hz,
                          panel_config->maximum_per_data_lane_bit_per_second());
  static constexpr int kExpectedHdmiPllClockRatio = 8;
  EXPECT_OK(pll_config);
  EXPECT_EQ(kExpectedHdmiPllClockRatio, static_cast<int>(pll_config->clock_factor));
}

TEST_F(PllTimingHdmiPllClockRatioCalculatedCorrectly, InnoluxP101dezFitipowerJd9364) {
  const PanelConfig* panel_config =
      GetPanelConfig(display::PanelType::kInnoluxP101dezFitipowerJd9364);
  ASSERT_NE(panel_config, nullptr);
  zx::result<HdmiPllConfigForMipiDsi> pll_config =
      Clock::GenerateHPLL(panel_config->display_timing.pixel_clock_frequency_hz,
                          panel_config->maximum_per_data_lane_bit_per_second());
  static constexpr int kExpectedHdmiPllClockRatio = 8;
  EXPECT_OK(pll_config);
  EXPECT_EQ(kExpectedHdmiPllClockRatio, static_cast<int>(pll_config->clock_factor));
}

TEST_F(PllTimingHdmiPllClockRatioCalculatedCorrectly, BoeTv101wxmFitipowerJd9364) {
  const PanelConfig* panel_config = GetPanelConfig(display::PanelType::kBoeTv101wxmFitipowerJd9364);
  ASSERT_NE(panel_config, nullptr);
  zx::result<HdmiPllConfigForMipiDsi> pll_config =
      Clock::GenerateHPLL(panel_config->display_timing.pixel_clock_frequency_hz,
                          panel_config->maximum_per_data_lane_bit_per_second());
  static constexpr int kExpectedHdmiPllClockRatio = 8;
  EXPECT_OK(pll_config);
  EXPECT_EQ(kExpectedHdmiPllClockRatio, static_cast<int>(pll_config->clock_factor));
}

void ConfigureDisplayHiuMasks(fake_registers::FakeRegisters& fake_registers) {
  for (const auto& entry : aml_registers::kDisplayHiuMasks) {
    fake_registers.SetMask<uint32_t>(entry.mmio_offset, entry.value, entry.count);
  }
}

class DisplayHiuRegistersTest : public ::testing::Test {
 protected:
  void SetUp() override {
    ASSERT_OK(loop_.StartThread("fake-registers-loop"));
    ConfigureDisplayHiuMasks(fake_registers_);
    ao_rti_registers_.SetMask<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET,
                                        aml_registers::DISPLAY_AO_RTI_SLEEP0_MASK);
  }

  void TearDown() override { loop_.Shutdown(); }

  zx::result<registers::Registers> CreateHiuRegisters() {
    zx::result client = fake_registers_.Connect();
    if (client.is_error()) {
      return client.take_error();
    }
    return registers::Registers::Create(std::move(*client));
  }

  zx::result<registers::Registers> CreateAoRtiRegisters() {
    zx::result client = ao_rti_registers_.Connect();
    if (client.is_error()) {
      return client.take_error();
    }
    return registers::Registers::Create(std::move(*client));
  }

  zx::result<std::unique_ptr<Vpu>> CreateVpu() {
    zx::result hhi_registers = CreateHiuRegisters();
    if (hhi_registers.is_error()) {
      return hhi_registers.take_error();
    }
    zx::result ao_rti_regs = CreateAoRtiRegisters();
    if (ao_rti_regs.is_error()) {
      return ao_rti_regs.take_error();
    }
    return zx::ok(std::make_unique<Vpu>(fdf_testing::CreateMmioBuffer(0x40000),
                                        std::move(*hhi_registers), std::move(*ao_rti_regs),
                                        fdf_testing::CreateMmioBuffer(0x1000)));
  }

  void SeedHdmiPllLocked() {
    const uint32_t kHdmiPllLockBits =
        HdmiPllControl0::Get().FromValue(0).set_is_locked(true).set_is_locked_a(true).reg_value();
    fake_registers_.SetReadOnlyMask<uint32_t>(HdmiPllControl0::Get().addr(), kHdmiPllLockBits);
    fake_registers_.SetRegister<uint32_t>(HdmiPllControl0::Get().addr(), kHdmiPllLockBits);
  }

  fake_registers::FakeRegisters& fake_registers() { return fake_registers_; }
  fake_registers::FakeRegisters& ao_rti_registers() { return ao_rti_registers_; }

 private:
  fdf_testing::ScopedGlobalLogger logger_;
  async::Loop loop_{&kAsyncLoopConfigNeverAttachToThread};
  fake_registers::FakeRegisters fake_registers_{loop_.dispatcher()};
  fake_registers::FakeRegisters ao_rti_registers_{loop_.dispatcher()};
};

TEST_F(DisplayHiuRegistersTest, DisableUpdatesHiuRegistersViaRegistersIo) {
  fake_registers().SetRegister<uint32_t>(VideoClockOutputControl::Get().addr(), 0xffff'ffff);
  fake_registers().SetRegister<uint32_t>(VideoClock2Control::Get().addr(), 0xffff'ffff);
  fake_registers().SetRegister<uint32_t>(HdmiPllControl0::Get().addr(), 0xffff'ffff);

  zx::result hhi_registers = CreateHiuRegisters();
  ASSERT_OK(hhi_registers);

  Clock clock(fdf_testing::CreateMmioBuffer(0x40000), std::move(*hhi_registers),
              /*clock_enabled=*/true);
  clock.Disable();

  auto output_ctrl = VideoClockOutputControl::Get().FromValue(
      fake_registers().GetRegister<uint32_t>(VideoClockOutputControl::Get().addr()));
  EXPECT_FALSE(output_ctrl.encoder_lvds_enabled());

  auto clk2_ctrl = VideoClock2Control::Get().FromValue(
      fake_registers().GetRegister<uint32_t>(VideoClock2Control::Get().addr()));
  EXPECT_FALSE(clk2_ctrl.div1_enabled());
  EXPECT_FALSE(clk2_ctrl.div2_enabled());
  EXPECT_FALSE(clk2_ctrl.div4_enabled());
  EXPECT_FALSE(clk2_ctrl.div6_enabled());
  EXPECT_FALSE(clk2_ctrl.div12_enabled());
  EXPECT_FALSE(clk2_ctrl.clock_enabled());

  auto pll_ctrl0 = HdmiPllControl0::Get().FromValue(
      fake_registers().GetRegister<uint32_t>(HdmiPllControl0::Get().addr()));
  EXPECT_FALSE(pll_ctrl0.pll_enabled());
}

TEST_F(DisplayHiuRegistersTest, VpuPowerAndClockPreserveNonDisplayHiuBits) {
  // Seed HHI_MEM_PD_REG0 with all bits set (including USB and GE2D bits outside
  // DISPLAY_MEM_PD_REG0_HDMI_MASK).
  constexpr uint32_t kNonDisplayMemPdBits = ~aml_registers::DISPLAY_MEM_PD_REG0_HDMI_MASK;
  fake_registers().SetRegister<uint32_t>(MemoryPower0::Get().addr(), 0xffff'ffff);
  fake_registers().SetRegister<uint32_t>(VpuMemoryPower2::Get().addr(), 0xffff'ffff);

  zx::result<std::unique_ptr<Vpu>> vpu_result = CreateVpu();
  ASSERT_OK(vpu_result);
  std::unique_ptr<Vpu> vpu_ptr = std::move(vpu_result).value();
  Vpu& vpu = *vpu_ptr;

  EXPECT_OK(vpu.PowerOn());
  EXPECT_EQ(
      fake_registers().GetRegister<uint32_t>(MemoryPower0::Get().addr()) & kNonDisplayMemPdBits,
      kNonDisplayMemPdBits);
  auto vpu_clk = VpuClockControl::Get().FromValue(
      fake_registers().GetRegister<uint32_t>(VpuClockControl::Get().addr()));
  EXPECT_TRUE(vpu_clk.branch0_mux_enabled());

  EXPECT_OK(vpu.AfbcPower(/*power_on=*/true));
  auto vpu_mem_pd2 = VpuMemoryPower2::Get().FromValue(
      fake_registers().GetRegister<uint32_t>(VpuMemoryPower2::Get().addr()));
  EXPECT_EQ(vpu_mem_pd2.mali_afbc_decoder_power(), MemoryPowerDomainMode::kPoweredOn);

  EXPECT_OK(vpu.AfbcPower(/*power_on=*/false));
  vpu_mem_pd2 = VpuMemoryPower2::Get().FromValue(
      fake_registers().GetRegister<uint32_t>(VpuMemoryPower2::Get().addr()));
  EXPECT_EQ(vpu_mem_pd2.mali_afbc_decoder_power(), MemoryPowerDomainMode::kPoweredOff);

  EXPECT_OK(vpu.PowerOff());
  EXPECT_EQ(
      fake_registers().GetRegister<uint32_t>(MemoryPower0::Get().addr()) & kNonDisplayMemPdBits,
      kNonDisplayMemPdBits);
  vpu_clk = VpuClockControl::Get().FromValue(
      fake_registers().GetRegister<uint32_t>(VpuClockControl::Get().addr()));
  EXPECT_FALSE(vpu_clk.branch0_mux_enabled());
}

TEST_F(DisplayHiuRegistersTest, VpuPowerOnAndOffUpdateAoRtiAndPreserveUngrantedBits) {
  constexpr uint32_t kNonDisplayAoRtiBits = ~aml_registers::DISPLAY_AO_RTI_SLEEP0_MASK;
  const uint32_t kIsolatedOnly = AlwaysOnGeneralPowerSleep::Get()
                                     .FromValue(0)
                                     .set_vpu_hdmi_isolation_enabled_s905d2_a311d(true)
                                     .reg_value();
  const uint32_t kIsolatedAndPoweredOff = AlwaysOnGeneralPowerSleep::Get()
                                              .FromValue(0)
                                              .set_vpu_hdmi_isolation_enabled_s905d2_a311d(true)
                                              .set_vpu_hdmi_powered_off(true)
                                              .reg_value();
  ao_rti_registers().SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET,
                                           0xffff'ffffu);

  zx::result<std::unique_ptr<Vpu>> vpu_result = CreateVpu();
  ASSERT_OK(vpu_result);
  std::unique_ptr<Vpu> vpu_ptr = std::move(vpu_result).value();
  Vpu& vpu = *vpu_ptr;

  EXPECT_OK(vpu.PowerOn());

  const auto power_on_writes = ao_rti_registers().writes();
  ASSERT_EQ(power_on_writes.size(), 2u);
  EXPECT_EQ(power_on_writes[0].offset, aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET);
  EXPECT_EQ(power_on_writes[0].mask, aml_registers::DISPLAY_AO_RTI_SLEEP0_MASK);
  EXPECT_EQ(power_on_writes[0].value, kIsolatedOnly);
  EXPECT_EQ(power_on_writes[1].offset, aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET);
  EXPECT_EQ(power_on_writes[1].mask, aml_registers::DISPLAY_AO_RTI_SLEEP0_MASK);
  EXPECT_EQ(power_on_writes[1].value, 0u);
  EXPECT_EQ(ao_rti_registers().GetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET),
            kNonDisplayAoRtiBits);

  EXPECT_OK(vpu.PowerOff());

  const auto all_writes = ao_rti_registers().writes();
  ASSERT_EQ(all_writes.size(), 4u);
  EXPECT_EQ(all_writes[2].offset, aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET);
  EXPECT_EQ(all_writes[2].mask, aml_registers::DISPLAY_AO_RTI_SLEEP0_MASK);
  EXPECT_EQ(all_writes[2].value, kIsolatedOnly);
  EXPECT_EQ(all_writes[3].offset, aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET);
  EXPECT_EQ(all_writes[3].mask, aml_registers::DISPLAY_AO_RTI_SLEEP0_MASK);
  EXPECT_EQ(all_writes[3].value, kIsolatedAndPoweredOff);
  EXPECT_EQ(ao_rti_registers().GetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET),
            0xffff'ffffu);
}

TEST_F(DisplayHiuRegistersTest, VpuPowerOnReturnsHiuWriteError) {
  zx::result<std::unique_ptr<Vpu>> vpu_result = CreateVpu();
  ASSERT_OK(vpu_result);
  std::unique_ptr<Vpu> vpu_ptr = std::move(vpu_result).value();
  Vpu& vpu = *vpu_ptr;

  fake_registers().InjectNextWriteError(ZX_ERR_IO);
  EXPECT_STATUS(vpu.PowerOn(), ZX_ERR_IO);
}

TEST_F(DisplayHiuRegistersTest, VpuPowerOnReturnsAoRtiWriteError) {
  zx::result<std::unique_ptr<Vpu>> vpu_result = CreateVpu();
  ASSERT_OK(vpu_result);
  std::unique_ptr<Vpu> vpu_ptr = std::move(vpu_result).value();
  Vpu& vpu = *vpu_ptr;

  ao_rti_registers().InjectNextWriteError(ZX_ERR_IO);
  EXPECT_STATUS(vpu.PowerOn(), ZX_ERR_IO);
  EXPECT_TRUE(fake_registers().writes().empty());
}

TEST_F(DisplayHiuRegistersTest, VpuPowerOffReturnsAoRtiWriteError) {
  zx::result<std::unique_ptr<Vpu>> vpu_result = CreateVpu();
  ASSERT_OK(vpu_result);
  std::unique_ptr<Vpu> vpu_ptr = std::move(vpu_result).value();
  Vpu& vpu = *vpu_ptr;

  ao_rti_registers().InjectNextWriteError(ZX_ERR_IO);
  EXPECT_STATUS(vpu.PowerOff(), ZX_ERR_IO);
  EXPECT_TRUE(fake_registers().writes().empty());
}

TEST_F(DisplayHiuRegistersTest, VpuPowerOffHiuMemoryWriteErrorStillPowersOffAoRti) {
  const uint32_t kIsolatedOnly = AlwaysOnGeneralPowerSleep::Get()
                                     .FromValue(0)
                                     .set_vpu_hdmi_isolation_enabled_s905d2_a311d(true)
                                     .reg_value();
  const uint32_t kIsolatedAndPoweredOff = AlwaysOnGeneralPowerSleep::Get()
                                              .FromValue(0)
                                              .set_vpu_hdmi_isolation_enabled_s905d2_a311d(true)
                                              .set_vpu_hdmi_powered_off(true)
                                              .reg_value();
  ao_rti_registers().SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET, 0u);
  fake_registers().SetRegister<uint32_t>(VideoAdvancedPeripheralBusClockControl::Get().addr(),
                                         VideoAdvancedPeripheralBusClockControl::Get()
                                             .FromValue(0)
                                             .set_branch0_mux_enabled(true)
                                             .reg_value());
  fake_registers().SetRegister<uint32_t>(
      VpuClockControl::Get().addr(),
      VpuClockControl::Get().FromValue(0).set_branch0_mux_enabled(true).reg_value());

  zx::result<std::unique_ptr<Vpu>> vpu_result = CreateVpu();
  ASSERT_OK(vpu_result);
  std::unique_ptr<Vpu> vpu_ptr = std::move(vpu_result).value();
  Vpu& vpu = *vpu_ptr;

  fake_registers().InjectNextWriteError(ZX_ERR_IO);
  EXPECT_STATUS(vpu.PowerOff(), ZX_ERR_IO);

  const auto ao_rti_writes = ao_rti_registers().writes();
  ASSERT_EQ(ao_rti_writes.size(), 2u);
  EXPECT_EQ(ao_rti_writes[0].offset, aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET);
  EXPECT_EQ(ao_rti_writes[0].mask, aml_registers::DISPLAY_AO_RTI_SLEEP0_MASK);
  EXPECT_EQ(ao_rti_writes[0].value, kIsolatedOnly);
  EXPECT_EQ(ao_rti_writes[1].offset, aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET);
  EXPECT_EQ(ao_rti_writes[1].mask, aml_registers::DISPLAY_AO_RTI_SLEEP0_MASK);
  EXPECT_EQ(ao_rti_writes[1].value, kIsolatedAndPoweredOff);
  EXPECT_EQ(ao_rti_registers().GetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET),
            kIsolatedAndPoweredOff);

  auto vapb_clk = VideoAdvancedPeripheralBusClockControl::Get().FromValue(
      fake_registers().GetRegister<uint32_t>(VideoAdvancedPeripheralBusClockControl::Get().addr()));
  EXPECT_FALSE(vapb_clk.branch0_mux_enabled());
  auto vpu_clk = VpuClockControl::Get().FromValue(
      fake_registers().GetRegister<uint32_t>(VpuClockControl::Get().addr()));
  EXPECT_FALSE(vpu_clk.branch0_mux_enabled());
}

TEST_F(DisplayHiuRegistersTest, EnableUpdatesHiuRegistersViaRegistersIo) {
  SeedHdmiPllLocked();

  zx::result hhi_registers = CreateHiuRegisters();
  ASSERT_OK(hhi_registers);

  Clock clock(fdf_testing::CreateMmioBuffer(0x40000), std::move(*hhi_registers),
              /*clock_enabled=*/false);
  const PanelConfig* panel_config =
      GetPanelConfig(display::PanelType::kBoeTv070wsmFitipowerJd9364Astro);
  ASSERT_NE(panel_config, nullptr);
  EXPECT_OK(clock.Enable(*panel_config));

  auto output_ctrl = VideoClockOutputControl::Get().FromValue(
      fake_registers().GetRegister<uint32_t>(VideoClockOutputControl::Get().addr()));
  EXPECT_TRUE(output_ctrl.encoder_lvds_enabled());

  auto clk2_ctrl = VideoClock2Control::Get().FromValue(
      fake_registers().GetRegister<uint32_t>(VideoClock2Control::Get().addr()));
  EXPECT_TRUE(clk2_ctrl.clock_enabled());
}

TEST_F(DisplayHiuRegistersTest, ClockEnableReturnsHiuWriteError) {
  SeedHdmiPllLocked();

  zx::result hhi_registers = CreateHiuRegisters();
  ASSERT_OK(hhi_registers);

  Clock clock(fdf_testing::CreateMmioBuffer(0x40000), std::move(*hhi_registers),
              /*clock_enabled=*/false);
  const PanelConfig* panel_config =
      GetPanelConfig(display::PanelType::kBoeTv070wsmFitipowerJd9364Astro);
  ASSERT_NE(panel_config, nullptr);
  fake_registers().InjectNextWriteError(ZX_ERR_IO);
  EXPECT_STATUS(clock.Enable(*panel_config), ZX_ERR_IO);
}

PanelConfig CreateTestPanelConfig(const PanelConfig& base_panel_config) {
  static constexpr uint8_t kNoopDsiSequence[] = {kDsiOpSleep, 0};
  static constexpr PowerOp kSignalOnlyPowerSequence[] = {
      {.op = kPowerOpSignal, .index = 0, .value = 0, .sleep_ms = 0},
      {.op = kPowerOpExit, .index = 0, .value = 0, .sleep_ms = 0},
  };
  return PanelConfig{
      .name = base_panel_config.name,
      .dsi_on = kNoopDsiSequence,
      .dsi_off = kNoopDsiSequence,
      .power_on = kSignalOnlyPowerSequence,
      .power_off = kSignalOnlyPowerSequence,
      .dphy_data_lane_count = base_panel_config.dphy_data_lane_count,
      .maximum_dphy_clock_lane_frequency_hz =
          base_panel_config.maximum_dphy_clock_lane_frequency_hz,
      .display_timing = base_panel_config.display_timing,
  };
}

// Builds a DsiHost for the Astro panel that drives the fake HIU registers.
class DisplayHiuDsiHostTest : public DisplayHiuRegistersTest {
 protected:
  static constexpr display::PanelType kPanelType =
      display::PanelType::kBoeTv070wsmFitipowerJd9364Astro;

  void SetUp() override {
    DisplayHiuRegistersTest::SetUp();

    const PanelConfig* base_panel_config = GetPanelConfig(kPanelType);
    ASSERT_NE(base_panel_config, nullptr);
    panel_config_ = std::make_unique<PanelConfig>(CreateTestPanelConfig(*base_panel_config));

    zx::result hhi_registers = CreateHiuRegisters();
    ASSERT_OK(hhi_registers);

    auto [gpio1_client, gpio1_server] = fidl::Endpoints<fuchsia_hardware_gpio::Gpio>::Create();
    auto [gpio2_client, gpio2_server] = fidl::Endpoints<fuchsia_hardware_gpio::Gpio>::Create();
    gpio1_server_ = std::move(gpio1_server);
    gpio2_server_ = std::move(gpio2_server);

    auto dw_dsi =
        std::make_unique<designware_dsi::DsiHostController>(fdf_testing::CreateMmioBuffer(0x1000));
    auto lcd = std::make_unique<Lcd>(kPanelType, panel_config_.get(), dw_dsi.get(),
                                     std::move(gpio2_client), /*enabled=*/false);
    auto phy = std::make_unique<MipiPhy>(fdf_testing::CreateMmioBuffer(0x1000), dw_dsi.get(),
                                         /*enabled=*/true);
    dsi_host_ = std::make_unique<DsiHost>(
        kPanelType, panel_config_.get(), fdf_testing::CreateMmioBuffer(0x1000),
        std::move(*hhi_registers), std::move(gpio1_client), std::move(dw_dsi), std::move(lcd),
        std::move(phy), /*enabled=*/false);

    zx::result<HdmiPllConfigForMipiDsi> pll_config =
        Clock::GenerateHPLL(panel_config_->display_timing.pixel_clock_frequency_hz,
                            panel_config_->maximum_per_data_lane_bit_per_second());
    ASSERT_OK(pll_config);
    dphy_data_lane_bits_per_second_ = pll_config->dphy_data_lane_bits_per_second;
  }

  DsiHost& dsi_host() { return *dsi_host_; }
  int64_t dphy_data_lane_bits_per_second() const { return dphy_data_lane_bits_per_second_; }

 private:
  // Declared before `dsi_host_`, which keeps pointers into it.
  std::unique_ptr<PanelConfig> panel_config_;
  fidl::ServerEnd<fuchsia_hardware_gpio::Gpio> gpio1_server_;
  fidl::ServerEnd<fuchsia_hardware_gpio::Gpio> gpio2_server_;
  std::unique_ptr<DsiHost> dsi_host_;
  int64_t dphy_data_lane_bits_per_second_ = 0;
};

TEST_F(DisplayHiuDsiHostTest, DsiHostPhyEnableAndDisableViaRegistersIo) {
  EXPECT_OK(dsi_host().Enable(dphy_data_lane_bits_per_second()));
  EXPECT_EQ(
      fake_registers().GetRegister<uint32_t>(HHI_MIPI_CNTL0),
      static_cast<uint32_t>(MIPI_CNTL0_CMN_REF_GEN_CTRL(0x29) | MIPI_CNTL0_VREF_SEL(VREF_SEL_VR) |
                            MIPI_CNTL0_LREF_SEL(LREF_SEL_L_ROUT) | MIPI_CNTL0_LBG_EN |
                            MIPI_CNTL0_VR_TRIM_CNTL(0x7) | MIPI_CNTL0_VR_GEN_FROM_LGB_EN));
  EXPECT_EQ(fake_registers().GetRegister<uint32_t>(HHI_MIPI_CNTL1),
            static_cast<uint32_t>(MIPI_CNTL1_DSI_VBG_EN | MIPI_CNTL1_CTL));
  EXPECT_EQ(fake_registers().GetRegister<uint32_t>(HHI_MIPI_CNTL2),
            static_cast<uint32_t>(MIPI_CNTL2_DEFAULT_VAL));

  dsi_host().Disable();
  EXPECT_EQ(fake_registers().GetRegister<uint32_t>(HHI_MIPI_CNTL0), 0u);
  EXPECT_EQ(fake_registers().GetRegister<uint32_t>(HHI_MIPI_CNTL1), 0u);
  EXPECT_EQ(fake_registers().GetRegister<uint32_t>(HHI_MIPI_CNTL2), 0u);
}

TEST_F(DisplayHiuDsiHostTest, DsiHostEnableReturnsHiuWriteError) {
  fake_registers().InjectNextWriteError(ZX_ERR_IO);
  EXPECT_STATUS(dsi_host().Enable(dphy_data_lane_bits_per_second()), ZX_ERR_IO);
}

class StubHdmiTransmitterController : public designware_hdmi::HdmiTransmitterController {
 public:
  zx_status_t InitHw() override { return ZX_OK; }
  zx::result<fbl::Vector<uint8_t>> ReadExtendedEdid() override {
    return zx::ok(fbl::Vector<uint8_t>{});
  }
  void ConfigHdmitx(const designware_hdmi::ColorParam& color_param,
                    const display::DisplayTiming& mode,
                    const designware_hdmi::hdmi_param_tx& p) override {}
  void SetupInterrupts() override {}
  void Reset() override {}
  void SetupScdc(bool is4k) override {}
  void ResetFc() override {}
  void SetFcScramblerCtrl(bool is4k) override {}
  void PrintRegisters() override {}
};

constexpr display::DisplayTiming kDisplayTiming1080p60 = {
    .horizontal_active_px = 1920,
    .horizontal_front_porch_px = 88,
    .horizontal_sync_width_px = 44,
    .horizontal_back_porch_px = 148,
    .vertical_active_lines = 1080,
    .vertical_front_porch_lines = 4,
    .vertical_sync_width_lines = 5,
    .vertical_back_porch_lines = 36,
    .pixel_clock_frequency_hz = 148'500'000,
    .fields_per_frame = display::FieldsPerFrame::kProgressive,
    .hsync_polarity = display::SyncPolarity::kPositive,
    .vsync_polarity = display::SyncPolarity::kPositive,
    .vblank_alternates = false,
    .pixel_repetition = 0,
};

TEST_F(DisplayHiuRegistersTest, HdmiHostHiuGrantsAndModeSet) {
  SeedHdmiPllLocked();
  fake_registers().SetRegister<uint32_t>(
      HhiGclkMpeg2Reg::Get().addr(),
      HhiGclkMpeg2Reg::Get().FromValue(0xffff'feffu).set_clk81_en(false).reg_value());

  zx::result hhi_registers = CreateHiuRegisters();
  ASSERT_OK(hhi_registers);

  auto dw_hdmi = std::make_unique<StubHdmiTransmitterController>();
  auto hdmi_tx = std::make_unique<HdmiTransmitter>(
      std::move(dw_hdmi), fdf_testing::CreateMmioBuffer(0x10000), zx::resource{});
  HdmiHost hdmi_host(std::move(hdmi_tx), fdf_testing::CreateMmioBuffer(0x40000),
                     std::move(*hhi_registers), fdf_testing::CreateMmioBuffer(0x1000));

  EXPECT_OK(hdmi_host.HostOn());
  auto mpeg2 = HhiGclkMpeg2Reg::Get().FromValue(
      fake_registers().GetRegister<uint32_t>(HhiGclkMpeg2Reg::Get().addr()));
  EXPECT_TRUE(mpeg2.clk81_en());
  EXPECT_EQ(fake_registers().GetRegister<uint32_t>(HhiGclkMpeg2Reg::Get().addr()),
            HhiGclkMpeg2Reg::Get().FromValue(0xffff'feffu).set_clk81_en(true).reg_value());

  ASSERT_TRUE(hdmi_host.IsDisplayTimingSupported(kDisplayTiming1080p60));
  EXPECT_OK(hdmi_host.ModeSet(kDisplayTiming1080p60));

  auto pll_ctrl0 = HdmiPllControl0::Get().FromValue(
      fake_registers().GetRegister<uint32_t>(HdmiPllControl0::Get().addr()));
  EXPECT_TRUE(pll_ctrl0.pll_enabled());
  EXPECT_TRUE(pll_ctrl0.hdmi_clock_out_enabled());
  EXPECT_EQ(fake_registers().GetRegister<uint32_t>(HdmiPllControl5::Get().addr()), 0x3927'2000u);

  auto clk_tree = HdmiClockTreeControl::Get().FromValue(
      fake_registers().GetRegister<uint32_t>(HdmiClockTreeControl::Get().addr()));
  EXPECT_TRUE(clk_tree.clock_output_enabled());

  auto hdmi_clk = HdmiClockControl::Get().FromValue(
      fake_registers().GetRegister<uint32_t>(HdmiClockControl::Get().addr()));
  EXPECT_TRUE(hdmi_clk.hdmi_tx_system_clock_enabled());
  EXPECT_EQ(hdmi_clk.hdmi_tx_pixel_clock_selection(),
            HdmiClockControl::HdmiTxPixelClockSource::kVideoClock1);

  auto vid_clk1 = VideoClock1Control::Get().FromValue(
      fake_registers().GetRegister<uint32_t>(VideoClock1Control::Get().addr()));
  EXPECT_EQ(vid_clk1.mux_source(), VideoClockMuxSource::kVideoPll);
  EXPECT_TRUE(vid_clk1.divider0_enabled());

  auto vid_out = VideoClockOutputControl::Get().FromValue(
      fake_registers().GetRegister<uint32_t>(VideoClockOutputControl::Get().addr()));
  EXPECT_TRUE(vid_out.hdmi_tx_pixel_clock_enabled());
  EXPECT_TRUE(vid_out.encoder_progressive_enabled());

  EXPECT_EQ(fake_registers().GetRegister<uint32_t>(HHI_HDMI_PHY_CNTL3), 0x2ab0'ff3bu);
  EXPECT_EQ(fake_registers().GetRegister<uint32_t>(HHI_HDMI_PHY_CNTL5), 0x3u);

  hdmi_host.HostOff();
  EXPECT_EQ(fake_registers().GetRegister<uint32_t>(HHI_HDMI_PHY_CNTL0), 0u);
  EXPECT_EQ(fake_registers().GetRegister<uint32_t>(HHI_HDMI_PHY_CNTL3), 0u);
  pll_ctrl0 = HdmiPllControl0::Get().FromValue(
      fake_registers().GetRegister<uint32_t>(HdmiPllControl0::Get().addr()));
  EXPECT_FALSE(pll_ctrl0.pll_enabled());
}

TEST_F(DisplayHiuRegistersTest, HdmiHostModeSetReturnsHiuWriteError) {
  SeedHdmiPllLocked();

  zx::result hhi_registers = CreateHiuRegisters();
  ASSERT_OK(hhi_registers);

  auto dw_hdmi = std::make_unique<StubHdmiTransmitterController>();
  auto hdmi_tx = std::make_unique<HdmiTransmitter>(
      std::move(dw_hdmi), fdf_testing::CreateMmioBuffer(0x10000), zx::resource{});
  HdmiHost hdmi_host(std::move(hdmi_tx), fdf_testing::CreateMmioBuffer(0x40000),
                     std::move(*hhi_registers), fdf_testing::CreateMmioBuffer(0x1000));

  fake_registers().InjectNextWriteError(ZX_ERR_IO);
  EXPECT_STATUS(hdmi_host.ModeSet(kDisplayTiming1080p60), ZX_ERR_IO);
}

}  // namespace

}  // namespace amlogic_display
