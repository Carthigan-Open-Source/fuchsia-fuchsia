// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "aml-nna.h"

#include <lib/driver/fake-clock/cpp/fake-clock.h>
#include <lib/driver/fake-platform-device/cpp/fake-pdev.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/fake-registers/fake-registers.h>

#include <string>
#include <string_view>

#include <gtest/gtest.h>
#include <soc/aml-s905d3/s905d3-hw.h>

#include "s905d3-nna-regs.h"
#include "src/lib/testing/predicates/status.h"
#include "t931-nna-regs.h"

namespace aml_nna {
namespace {

class AmlNnaTestEnvironment : public fdf_testing::Environment {
 public:
  void Init(std::string_view board_name) {
    pdev_.SetConfig({
        .board_info{{
            .board_name = std::string(board_name),
        }},
    });
  }

  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    auto* dispatcher = fdf::Dispatcher::GetCurrent()->async_dispatcher();

    {
      zx::result result = to_driver_vfs.AddService<fuchsia_hardware_platform_device::Service>(
          pdev_.GetInstanceHandler(dispatcher), AmlNnaDriver::kPlatformDeviceParentName);
      if (result.is_error()) {
        return result.take_error();
      }
    }

    {
      zx::result result = to_driver_vfs.AddService<fuchsia_hardware_registers::Service>(
          reset_register_.GetInstanceHandler(), AmlNnaDriver::kResetRegisterParentName);
      if (result.is_error()) {
        return result.take_error();
      }
    }

    {
      zx::result result = to_driver_vfs.AddService<fuchsia_hardware_registers::Service>(
          memory_pd_register_.GetInstanceHandler(), AmlNnaDriver::kMemoryPdRegisterParentName);
      if (result.is_error()) {
        return result.take_error();
      }
    }

    {
      zx::result result = to_driver_vfs.AddService<fuchsia_hardware_registers::Service>(
          ao_rti_register_.GetInstanceHandler(), AmlNnaDriver::kAoRtiRegisterParentName);
      if (result.is_error()) {
        return result.take_error();
      }
    }

    {
      zx::result result = to_driver_vfs.AddService<fuchsia_hardware_clock::Service>(
          core_clock_.CreateInstanceHandler(dispatcher), AmlNnaDriver::kCoreClockParentName);
      if (result.is_error()) {
        return result.take_error();
      }
    }

    {
      zx::result result = to_driver_vfs.AddService<fuchsia_hardware_clock::Service>(
          axi_clock_.CreateInstanceHandler(dispatcher), AmlNnaDriver::kAxiClockParentName);
      if (result.is_error()) {
        return result.take_error();
      }
    }

    return zx::ok();
  }

  fake_registers::FakeRegisters& reset_register() { return reset_register_; }
  fake_registers::FakeRegisters& memory_pd_register() { return memory_pd_register_; }
  fake_registers::FakeRegisters& ao_rti_register() { return ao_rti_register_; }
  fdf_fake::FakeClock& core_clock() { return core_clock_; }
  fdf_fake::FakeClock& axi_clock() { return axi_clock_; }

 private:
  fdf_fake::FakePDev pdev_;
  fake_registers::FakeRegisters reset_register_{fdf::Dispatcher::GetCurrent()->async_dispatcher()};
  fake_registers::FakeRegisters memory_pd_register_{
      fdf::Dispatcher::GetCurrent()->async_dispatcher()};
  fake_registers::FakeRegisters ao_rti_register_{fdf::Dispatcher::GetCurrent()->async_dispatcher()};
  fdf_fake::FakeClock core_clock_{fdf::Dispatcher::GetCurrent()->async_dispatcher()};
  fdf_fake::FakeClock axi_clock_{fdf::Dispatcher::GetCurrent()->async_dispatcher()};
};

class FixtureConfig final {
 public:
  using DriverType = AmlNnaDriver;
  using EnvironmentType = AmlNnaTestEnvironment;
};

class AmlNnaTest : public ::testing::Test {
 public:
  void TearDown() override {
    if (driver_started_) {
      ASSERT_OK(driver_test_.StopDriver());
      driver_test_.RunInEnvironmentTypeContext([](auto& env) {
        EXPECT_FALSE(env.core_clock().enabled());
        EXPECT_FALSE(env.axi_clock().enabled());
      });
    }
  }

  void StartDriver(std::string_view board_name) {
    driver_test_.RunInEnvironmentTypeContext(
        [board_name = std::string(board_name)](auto& env) { env.Init(board_name); });
    ASSERT_OK(driver_test_.StartDriver());
    driver_started_ = true;
  }

  void SetUpAoRti(uint32_t mask) {
    driver_test_.RunInEnvironmentTypeContext([mask](auto& env) {
      auto& ao_rti_register = env.ao_rti_register();
      ao_rti_register.template SetMask<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET, mask);
      ao_rti_register.template SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET,
                                                     0xFFFFFFFF);
      ao_rti_register.template SetMask<uint32_t>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET, mask);
      ao_rti_register.template SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET,
                                                     0xFFFFFFFF);
    });
  }

  void SetUpMemoryPd(uint32_t reg0_offset, uint32_t reg1_offset) {
    driver_test_.RunInEnvironmentTypeContext([reg0_offset, reg1_offset](auto& env) {
      auto& memory_pd_register = env.memory_pd_register();
      memory_pd_register.template SetMask<uint32_t>(reg0_offset, aml_registers::NNA_MEM_PD_MASK);
      memory_pd_register.template SetRegister<uint32_t>(reg0_offset, 0xFFFFFFFF);
      memory_pd_register.template SetMask<uint32_t>(reg1_offset, aml_registers::NNA_MEM_PD_MASK);
      memory_pd_register.template SetRegister<uint32_t>(reg1_offset, 0xFFFFFFFF);
    });
  }

  void SetUpT931Start() {
    SetUpAoRti(aml_registers::T931_NNA_AO_RTI_MASK);
    SetUpMemoryPd(aml_registers::T931_HHI_NANOQ_MEM_PD_REG0_OFFSET,
                  aml_registers::T931_HHI_NANOQ_MEM_PD_REG1_OFFSET);
    driver_test_.RunInEnvironmentTypeContext([](auto& env) {
      env.Init("sherlock");
      env.reset_register().template SetMask<uint32_t>(T931NnaBlock.nna_regs.reset_level2_offset,
                                                      aml_registers::NNA_RESET2_LEVEL_MASK);
    });
  }

  // Expects the last two reset register writes, starting at index `first`, to pulse the NNA reset
  // bit low and then high.
  void ExpectNnaResetPulse(uint32_t offset, size_t first) {
    driver_test_.RunInEnvironmentTypeContext([offset, first](auto& env) {
      const auto writes = env.reset_register().writes();
      ASSERT_EQ(writes.size(), first + 2);
      for (uint32_t i = 0; i < 2; ++i) {
        EXPECT_EQ(writes[first + i].offset, offset);
        EXPECT_EQ(writes[first + i].mask, aml_registers::NNA_RESET2_LEVEL_MASK);
        EXPECT_EQ(writes[first + i].value,
                  Reset2LevelReg::Get(offset).FromValue(0).set_nna(i).reg_value());
      }
    });
  }

  void ExpectNnaPoweredOn(uint32_t reg0_offset, uint32_t reg1_offset, uint32_t ao_rti_mask) {
    driver_test_.RunInEnvironmentTypeContext([reg0_offset, reg1_offset, ao_rti_mask](auto& env) {
      EXPECT_EQ(env.ao_rti_register().template GetRegister<uint32_t>(
                    aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET),
                ~ao_rti_mask);
      EXPECT_EQ(env.ao_rti_register().template GetRegister<uint32_t>(
                    aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET),
                ~ao_rti_mask);
      const auto ao_rti_writes = env.ao_rti_register().writes();
      ASSERT_EQ(ao_rti_writes.size(), 2u);
      EXPECT_EQ(ao_rti_writes[0].offset, aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET);
      EXPECT_EQ(ao_rti_writes[0].mask, ao_rti_mask);
      EXPECT_EQ(ao_rti_writes[0].value, 0u);
      EXPECT_EQ(ao_rti_writes[1].offset, aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET);
      EXPECT_EQ(ao_rti_writes[1].mask, ao_rti_mask);
      EXPECT_EQ(ao_rti_writes[1].value, 0u);

      EXPECT_EQ(env.memory_pd_register().template GetRegister<uint32_t>(reg0_offset), 0u);
      EXPECT_EQ(env.memory_pd_register().template GetRegister<uint32_t>(reg1_offset), 0u);
      EXPECT_TRUE(env.core_clock().enabled());
      EXPECT_TRUE(env.axi_clock().enabled());
    });
  }

 protected:
  fdf_testing::BackgroundDriverTest<FixtureConfig>& driver_test() { return driver_test_; }

 private:
  fdf_testing::BackgroundDriverTest<FixtureConfig> driver_test_;
  bool driver_started_ = false;
};

TEST_F(AmlNnaTest, InitT931) {
  SetUpT931Start();
  StartDriver("sherlock");
  ExpectNnaPoweredOn(aml_registers::T931_HHI_NANOQ_MEM_PD_REG0_OFFSET,
                     aml_registers::T931_HHI_NANOQ_MEM_PD_REG1_OFFSET,
                     aml_registers::T931_NNA_AO_RTI_MASK);
  ExpectNnaResetPulse(T931NnaBlock.nna_regs.reset_level2_offset, 0);
}

TEST_F(AmlNnaTest, InitS905d3) {
  SetUpAoRti(aml_registers::S905D3_NNA_AO_RTI_MASK);
  SetUpMemoryPd(aml_registers::S905D3_HHI_NANOQ_MEM_PD_REG0_OFFSET,
                aml_registers::S905D3_HHI_NANOQ_MEM_PD_REG1_OFFSET);
  driver_test().RunInEnvironmentTypeContext([](auto& env) {
    env.reset_register().template SetMask<uint32_t>(S905D3_RESET1_LEVEL,
                                                    aml_registers::NNA_RESET2_LEVEL_MASK, 2);
  });

  StartDriver("nelson");
  ExpectNnaPoweredOn(aml_registers::S905D3_HHI_NANOQ_MEM_PD_REG0_OFFSET,
                     aml_registers::S905D3_HHI_NANOQ_MEM_PD_REG1_OFFSET,
                     aml_registers::S905D3_NNA_AO_RTI_MASK);
  ExpectNnaResetPulse(S905d3NnaBlock.nna_regs.reset_level2_offset, 0);
}

TEST_F(AmlNnaTest, InitMissingResetGrantFails) {
  SetUpAoRti(aml_registers::T931_NNA_AO_RTI_MASK);
  SetUpMemoryPd(aml_registers::T931_HHI_NANOQ_MEM_PD_REG0_OFFSET,
                aml_registers::T931_HHI_NANOQ_MEM_PD_REG1_OFFSET);
  driver_test().RunInEnvironmentTypeContext([](auto& env) { env.Init("sherlock"); });
  EXPECT_STATUS(driver_test().StartDriver(), ZX_ERR_OUT_OF_RANGE);
}

TEST_F(AmlNnaTest, InitMemoryPdGetMasksErrorFails) {
  driver_test().RunInEnvironmentTypeContext([](auto& env) {
    env.Init("sherlock");
    env.reset_register().template SetMask<uint32_t>(T931NnaBlock.nna_regs.reset_level2_offset,
                                                    aml_registers::NNA_RESET2_LEVEL_MASK);
    env.memory_pd_register().InjectGetMasksError(ZX_ERR_INTERNAL);
  });
  EXPECT_STATUS(driver_test().StartDriver(), ZX_ERR_INTERNAL);
}

TEST_F(AmlNnaTest, InitMemoryPdWriteErrorFails) {
  SetUpAoRti(aml_registers::T931_NNA_AO_RTI_MASK);
  SetUpMemoryPd(aml_registers::T931_HHI_NANOQ_MEM_PD_REG0_OFFSET,
                aml_registers::T931_HHI_NANOQ_MEM_PD_REG1_OFFSET);
  driver_test().RunInEnvironmentTypeContext([](auto& env) {
    env.Init("sherlock");
    env.reset_register().template SetMask<uint32_t>(T931NnaBlock.nna_regs.reset_level2_offset,
                                                    aml_registers::NNA_RESET2_LEVEL_MASK);
    env.memory_pd_register().InjectNextWriteError(ZX_ERR_IO);
  });
  EXPECT_STATUS(driver_test().StartDriver(), ZX_ERR_IO);
}

TEST_F(AmlNnaTest, InitAoRtiGetMasksErrorFails) {
  SetUpMemoryPd(aml_registers::T931_HHI_NANOQ_MEM_PD_REG0_OFFSET,
                aml_registers::T931_HHI_NANOQ_MEM_PD_REG1_OFFSET);
  driver_test().RunInEnvironmentTypeContext([](auto& env) {
    env.Init("sherlock");
    env.reset_register().template SetMask<uint32_t>(T931NnaBlock.nna_regs.reset_level2_offset,
                                                    aml_registers::NNA_RESET2_LEVEL_MASK);
    env.ao_rti_register().InjectGetMasksError(ZX_ERR_INTERNAL);
  });
  EXPECT_STATUS(driver_test().StartDriver(), ZX_ERR_INTERNAL);
}

TEST_F(AmlNnaTest, InitMissingAoRtiSleepGrantFails) {
  SetUpMemoryPd(aml_registers::T931_HHI_NANOQ_MEM_PD_REG0_OFFSET,
                aml_registers::T931_HHI_NANOQ_MEM_PD_REG1_OFFSET);
  driver_test().RunInEnvironmentTypeContext([](auto& env) {
    env.Init("sherlock");
    env.reset_register().template SetMask<uint32_t>(T931NnaBlock.nna_regs.reset_level2_offset,
                                                    aml_registers::NNA_RESET2_LEVEL_MASK);
  });
  EXPECT_STATUS(driver_test().StartDriver(), ZX_ERR_OUT_OF_RANGE);
}

TEST_F(AmlNnaTest, InitAoRtiSleepWriteErrorFails) {
  SetUpT931Start();
  driver_test().RunInEnvironmentTypeContext(
      [](auto& env) { env.ao_rti_register().InjectNextWriteError(ZX_ERR_IO); });
  EXPECT_STATUS(driver_test().StartDriver(), ZX_ERR_IO);
}

TEST_F(AmlNnaTest, InitMissingAoRtiIsoGrantFails) {
  SetUpMemoryPd(aml_registers::T931_HHI_NANOQ_MEM_PD_REG0_OFFSET,
                aml_registers::T931_HHI_NANOQ_MEM_PD_REG1_OFFSET);
  driver_test().RunInEnvironmentTypeContext([](auto& env) {
    env.Init("sherlock");
    env.reset_register().template SetMask<uint32_t>(T931NnaBlock.nna_regs.reset_level2_offset,
                                                    aml_registers::NNA_RESET2_LEVEL_MASK);
    env.ao_rti_register().template SetMask<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET,
                                                     aml_registers::T931_NNA_AO_RTI_MASK);
  });
  EXPECT_STATUS(driver_test().StartDriver(), ZX_ERR_OUT_OF_RANGE);
}

TEST_F(AmlNnaTest, InitCoreClockEnableErrorFails) {
  SetUpT931Start();
  driver_test().RunInEnvironmentTypeContext(
      [](auto& env) { env.core_clock().set_enable_result(zx::error(ZX_ERR_INTERNAL)); });
  EXPECT_STATUS(driver_test().StartDriver(), ZX_ERR_INTERNAL);
}

TEST_F(AmlNnaTest, InitAxiClockEnableErrorFails) {
  SetUpT931Start();
  driver_test().RunInEnvironmentTypeContext(
      [](auto& env) { env.axi_clock().set_enable_result(zx::error(ZX_ERR_TIMED_OUT)); });
  EXPECT_STATUS(driver_test().StartDriver(), ZX_ERR_TIMED_OUT);
  driver_test().RunInEnvironmentTypeContext([](auto& env) {
    EXPECT_FALSE(env.core_clock().enabled());
    EXPECT_FALSE(env.axi_clock().enabled());
  });
}

TEST_F(AmlNnaTest, ResetSuccess) {
  SetUpT931Start();
  StartDriver("sherlock");

  zx::result client_end = driver_test().Connect<fuchsia_hardware_vsi::PowerParentService::Power>();
  ASSERT_OK(client_end);
  fidl::WireSyncClient<fuchsia_hardware_vsi::PowerParent> client(std::move(client_end.value()));

  fidl::WireResult result = client->Reset();
  ASSERT_TRUE(result.ok()) << result.FormatDescription();
  ASSERT_TRUE(result->is_ok()) << zx_status_get_string(result->error_value());
  ExpectNnaResetPulse(T931NnaBlock.nna_regs.reset_level2_offset, 2);
}

TEST_F(AmlNnaTest, ResetRegistersIoWriteError) {
  SetUpT931Start();
  StartDriver("sherlock");

  zx::result client_end = driver_test().Connect<fuchsia_hardware_vsi::PowerParentService::Power>();
  ASSERT_OK(client_end);
  fidl::WireSyncClient<fuchsia_hardware_vsi::PowerParent> client(std::move(client_end.value()));

  driver_test().RunInEnvironmentTypeContext(
      [](auto& env) { env.reset_register().InjectNextWriteError(ZX_ERR_IO); });
  fidl::WireResult result = client->Reset();
  ASSERT_TRUE(result.ok()) << result.FormatDescription();
  ASSERT_TRUE(result->is_error());
  EXPECT_EQ(result->error_value(), ZX_ERR_IO);
}

}  // namespace
}  // namespace aml_nna
