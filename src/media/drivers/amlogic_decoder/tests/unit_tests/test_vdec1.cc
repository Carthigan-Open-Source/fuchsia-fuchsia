// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/async-loop/default.h>
#include <lib/async_patterns/testing/cpp/dispatcher_bound.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/driver/fake-bti/cpp/fake-bti.h>
#include <lib/driver/mmio/testing/cpp/test-helper.h>
#include <lib/fake-registers/fake-registers.h>
#include <lib/fdio/directory.h>
#include <lib/mmio-ptr/fake.h>

#include <memory>
#include <optional>

#include <gtest/gtest.h>
#include <soc/aml-common/aml-registers.h>

#include "amlogic-video.h"
#include "hevcdec.h"
#include "src/media/drivers/amlogic_decoder/decoder_core.h"
#include "vdec1.h"

namespace amlogic_decoder {
namespace test {
namespace {

fidl::SyncClient<fuchsia_sysmem2::Allocator> ConnectToSysmem() {
  auto connect_result = component::Connect<fuchsia_sysmem2::Allocator>();
  ZX_ASSERT(connect_result.is_ok());
  return fidl::SyncClient(std::move(*connect_result));
}

class FakeOwner : public DecoderCore::Owner {
 public:
  explicit FakeOwner(MmioRegisters* mmio) : mmio_(mmio) {
    zx::result bti = fake_bti::CreateFakeBti();
    EXPECT_EQ(ZX_OK, bti.status_value());
    bti_ = std::move(bti.value());
    allocator_ = ConnectToSysmem();
  }

  void set_device_type(DeviceType type) { device_type_ = type; }

  MmioRegisters* mmio() override { return mmio_; }
  zx_status_t UngateClocks() override {
    clocks_gated_ = false;
    return ZX_OK;
  }
  zx_status_t GateClocks() override {
    clocks_gated_ = true;
    return ZX_OK;
  }
  zx::unowned_bti bti() override { return zx::unowned_bti(bti_); }
  DeviceType device_type() override { return device_type_; }
  fidl::SyncClient<fuchsia_sysmem2::Allocator>& SysmemAllocatorSync() override {
    return allocator_;
  }
  void set_toggle_clock_result(ClockType type, zx_status_t status) {
    toggle_clock_results_[static_cast<int>(type)] = status;
  }

  zx_status_t ToggleClock(ClockType type, bool enable) override {
    if (enable && toggle_clock_results_[static_cast<int>(type)] != ZX_OK) {
      return toggle_clock_results_[static_cast<int>(type)];
    }
    enable_clock_state_[static_cast<int>(type)] = enable;
    return ZX_OK;
  }
  bool enable_clock_state(ClockType type) const {
    return enable_clock_state_[static_cast<int>(type)];
  }

  bool clocks_gated() const { return clocks_gated_; }

 private:
  zx::bti bti_;
  bool clocks_gated_ = true;
  fidl::SyncClient<fuchsia_sysmem2::Allocator> allocator_;
  MmioRegisters* mmio_;
  std::array<bool, static_cast<int>(ClockType::kMax)> enable_clock_state_{};
  std::array<zx_status_t, static_cast<int>(ClockType::kMax)> toggle_clock_results_{ZX_OK, ZX_OK};
  DeviceType device_type_ = DeviceType::kG12B;
};

struct FakeAoRtiNamespace {
  fake_registers::FakeRegisters fake_ao_rti_regs{async_get_default_dispatcher()};
};

struct FakeHiuRegisters {
  fake_registers::FakeRegisters fake_hiu_regs{async_get_default_dispatcher()};
};

constexpr uint32_t kDosbusMemorySize = 0x10000;
constexpr uint32_t kDmcMemorySize = 0x10000;
}  // namespace

class Vdec1UnitTest : public testing::Test {
 public:
  void SetUp() override {
    ASSERT_EQ(ZX_OK, loop_.StartThread("fake-ao-rti-thread"));
    zx::result ao_rti_client = fake_ao_rti_.SyncCall([](FakeAoRtiNamespace* ns) {
      ns->fake_ao_rti_regs.SetMask<uint32_t>(
          aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET,
          aml_registers::VDEC_AO_RTI_SLEEP_G12_MASK | aml_registers::VDEC_AO_RTI_SM1_MASK);
      ns->fake_ao_rti_regs.SetMask<uint32_t>(
          aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET,
          aml_registers::VDEC_AO_RTI_ISO_G12_MASK | aml_registers::VDEC_AO_RTI_SM1_MASK);
      return ns->fake_ao_rti_regs.Connect();
    });
    ASSERT_EQ(ZX_OK, ao_rti_client.status_value());
    zx::result ao_rti_regs = registers::Registers::Create(std::move(*ao_rti_client));
    ASSERT_EQ(ZX_OK, ao_rti_regs.status_value());
    aobus_.emplace(std::move(*ao_rti_regs));

    dosbus_ = fdf_testing::CreateMmioBuffer(kDosbusMemorySize, ZX_CACHE_POLICY_UNCACHED);
    dmc_ = fdf_testing::CreateMmioBuffer(kDmcMemorySize, ZX_CACHE_POLICY_UNCACHED);

    mmio_ = std::unique_ptr<MmioRegisters>(
        new MmioRegisters{&*dosbus_, &*aobus_, &*dmc_, /*hiubus=*/nullptr, /*reset=*/nullptr,
                          /*parser=*/nullptr, /*demux=*/nullptr});
  }

  void TearDown() override {
    mmio_.reset();
    aobus_.reset();
    fake_ao_rti_.reset();
    loop_.Shutdown();
  }

 protected:
  async::Loop loop_{&kAsyncLoopConfigNoAttachToCurrentThread};
  async_patterns::TestDispatcherBound<FakeAoRtiNamespace> fake_ao_rti_{loop_.dispatcher(),
                                                                       std::in_place};
  std::optional<DosRegisterIo> dosbus_;
  std::optional<registers::Registers> aobus_;
  std::optional<DmcRegisterIo> dmc_;

  std::unique_ptr<MmioRegisters> mmio_;
};

TEST_F(Vdec1UnitTest, PowerOn) {
  FakeOwner fake_owner(mmio_.get());
  auto decoder = std::make_unique<Vdec1>(&fake_owner);

  fake_ao_rti_.SyncCall([](FakeAoRtiNamespace* ns) {
    ns->fake_ao_rti_regs.SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET,
                                               0xffffffffu);
    ns->fake_ao_rti_regs.SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET,
                                               0xffffffffu);
  });

  const uint32_t non_vdec_dos_gclk_bits =
      DosGclkEn::Get().FromValue(0xffffffff).set_vdec_en(0).reg_value();
  DosGclkEn::Get().FromValue(non_vdec_dos_gclk_bits).WriteTo(fake_owner.mmio()->dosbus);
  {  // scope power_ref
    PowerReference power_ref(decoder.get());
    ASSERT_TRUE(power_ref.is_valid());
    // confirm non vdec bits weren't touched
    EXPECT_EQ(non_vdec_dos_gclk_bits,
              DosGclkEn::Get().ReadFrom(fake_owner.mmio()->dosbus).reg_value());
    fake_ao_rti_.SyncCall([](FakeAoRtiNamespace* ns) {
      EXPECT_EQ(
          ~aml_registers::VDEC_AO_RTI_VDEC1_ISO_G12_MASK,
          ns->fake_ao_rti_regs.GetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET));
      EXPECT_EQ(
          ~aml_registers::VDEC_AO_RTI_VDEC1_SLEEP_G12_MASK,
          ns->fake_ao_rti_regs.GetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET));
    });
    EXPECT_TRUE(fake_owner.enable_clock_state(ClockType::kGclkVdec));
    EXPECT_FALSE(fake_owner.clocks_gated());
  }  // ~power_ref
  EXPECT_FALSE(fake_owner.enable_clock_state(ClockType::kGclkVdec));
  EXPECT_TRUE(fake_owner.clocks_gated());
  fake_ao_rti_.SyncCall([](FakeAoRtiNamespace* ns) {
    EXPECT_EQ(0xffffffffu, ns->fake_ao_rti_regs.GetRegister<uint32_t>(
                               aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET));
    EXPECT_EQ(0xffffffffu, ns->fake_ao_rti_regs.GetRegister<uint32_t>(
                               aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET));
  });
}

TEST_F(Vdec1UnitTest, PowerOnSm1) {
  FakeOwner fake_owner(mmio_.get());

  fake_owner.set_device_type(DeviceType::kSM1);
  auto decoder = std::make_unique<Vdec1>(&fake_owner);

  fake_ao_rti_.SyncCall([](FakeAoRtiNamespace* ns) {
    ns->fake_ao_rti_regs.SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET,
                                               0xffffffffu);
    ns->fake_ao_rti_regs.SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET,
                                               0xffffffffu);
  });

  const uint32_t non_vdec_dos_gclk_bits =
      DosGclkEn::Get().FromValue(0xffffffff).set_vdec_en(0).reg_value();
  DosGclkEn::Get().FromValue(non_vdec_dos_gclk_bits).WriteTo(fake_owner.mmio()->dosbus);
  {  // scope power_ref
    PowerReference power_ref(decoder.get());
    ASSERT_TRUE(power_ref.is_valid());
    // confirm non vdec bits weren't touched
    EXPECT_EQ(non_vdec_dos_gclk_bits,
              DosGclkEn::Get().ReadFrom(fake_owner.mmio()->dosbus).reg_value());
    fake_ao_rti_.SyncCall([](FakeAoRtiNamespace* ns) {
      EXPECT_EQ(
          ~aml_registers::VDEC_AO_RTI_VDEC1_SM1_MASK,
          ns->fake_ao_rti_regs.GetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET));
      EXPECT_EQ(
          ~aml_registers::VDEC_AO_RTI_VDEC1_SM1_MASK,
          ns->fake_ao_rti_regs.GetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET));
    });

    EXPECT_TRUE(fake_owner.enable_clock_state(ClockType::kGclkVdec));
    EXPECT_FALSE(fake_owner.clocks_gated());
  }  // ~power_ref

  EXPECT_FALSE(fake_owner.enable_clock_state(ClockType::kGclkVdec));
  EXPECT_TRUE(fake_owner.clocks_gated());
  fake_ao_rti_.SyncCall([](FakeAoRtiNamespace* ns) {
    EXPECT_EQ(0xffffffffu, ns->fake_ao_rti_regs.GetRegister<uint32_t>(
                               aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET));
    EXPECT_EQ(0xffffffffu, ns->fake_ao_rti_regs.GetRegister<uint32_t>(
                               aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET));
  });
}

TEST_F(Vdec1UnitTest, PowerOnToggleClockErrorRollsBackAoRtiSleepAndClocks) {
  FakeOwner fake_owner(mmio_.get());
  auto decoder = std::make_unique<Vdec1>(&fake_owner);
  fake_ao_rti_.SyncCall([](FakeAoRtiNamespace* ns) {
    ns->fake_ao_rti_regs.SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET,
                                               0xffffffffu);
    ns->fake_ao_rti_regs.SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET,
                                               0xffffffffu);
  });
  fake_owner.set_toggle_clock_result(ClockType::kGclkVdec, ZX_ERR_INTERNAL);

  PowerReference power_ref(decoder.get());
  EXPECT_FALSE(power_ref.is_valid());
  EXPECT_EQ(ZX_ERR_INTERNAL, power_ref.status().status_value());
  EXPECT_FALSE(fake_owner.enable_clock_state(ClockType::kGclkVdec));
  EXPECT_TRUE(fake_owner.clocks_gated());
  fake_ao_rti_.SyncCall([](FakeAoRtiNamespace* ns) {
    EXPECT_EQ(0xffffffffu, ns->fake_ao_rti_regs.GetRegister<uint32_t>(
                               aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET));
    EXPECT_EQ(0xffffffffu, ns->fake_ao_rti_regs.GetRegister<uint32_t>(
                               aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET));
  });
}

TEST_F(Vdec1UnitTest, PowerOnSleepWriteErrorRollsBackClocks) {
  FakeOwner fake_owner(mmio_.get());
  auto decoder = std::make_unique<Vdec1>(&fake_owner);

  fake_ao_rti_.SyncCall([](FakeAoRtiNamespace* ns) {
    ns->fake_ao_rti_regs.SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET,
                                               0xffffffffu);
    ns->fake_ao_rti_regs.SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET,
                                               0xffffffffu);
    ns->fake_ao_rti_regs.InjectNextWriteError(ZX_ERR_IO);
  });

  EXPECT_EQ(ZX_ERR_IO, decoder->IncrementPowerRef());
  EXPECT_TRUE(fake_owner.clocks_gated());
  EXPECT_FALSE(fake_owner.enable_clock_state(ClockType::kGclkVdec));
  fake_ao_rti_.SyncCall([](FakeAoRtiNamespace* ns) {
    EXPECT_EQ(0xffffffffu, ns->fake_ao_rti_regs.GetRegister<uint32_t>(
                               aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET));
    EXPECT_EQ(0xffffffffu, ns->fake_ao_rti_regs.GetRegister<uint32_t>(
                               aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET));
  });

  EXPECT_EQ(ZX_OK, decoder->IncrementPowerRef());
  EXPECT_EQ(ZX_OK, decoder->DecrementPowerRef());
}

TEST_F(Vdec1UnitTest, PowerOnIsoWriteErrorRollsBack) {
  FakeOwner fake_owner(mmio_.get());
  auto decoder = std::make_unique<Vdec1>(&fake_owner);

  fake_ao_rti_.SyncCall([](FakeAoRtiNamespace* ns) {
    ns->fake_ao_rti_regs.SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET,
                                               0xffffffffu);
    ns->fake_ao_rti_regs.SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET,
                                               0xffffffffu);
    ns->fake_ao_rti_regs.SetMask<uint32_t>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET, 0);
  });

  EXPECT_EQ(ZX_ERR_INVALID_ARGS, decoder->IncrementPowerRef());
  EXPECT_EQ(~0u, DosMemPdVdec::Get().ReadFrom(fake_owner.mmio()->dosbus).reg_value());
  EXPECT_FALSE(fake_owner.enable_clock_state(ClockType::kGclkVdec));
  EXPECT_TRUE(fake_owner.clocks_gated());
  fake_ao_rti_.SyncCall([](FakeAoRtiNamespace* ns) {
    EXPECT_EQ(0xffffffffu, ns->fake_ao_rti_regs.GetRegister<uint32_t>(
                               aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET));
    EXPECT_EQ(0xffffffffu, ns->fake_ao_rti_regs.GetRegister<uint32_t>(
                               aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET));
    ns->fake_ao_rti_regs.SetMask<uint32_t>(
        aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET,
        aml_registers::VDEC_AO_RTI_ISO_G12_MASK | aml_registers::VDEC_AO_RTI_SM1_MASK);
  });

  EXPECT_EQ(ZX_OK, decoder->IncrementPowerRef());
  EXPECT_EQ(ZX_OK, decoder->DecrementPowerRef());
}

TEST_F(Vdec1UnitTest, PowerOffIsoWriteErrorRestoresSleepAndGatesClocks) {
  FakeOwner fake_owner(mmio_.get());
  auto decoder = std::make_unique<Vdec1>(&fake_owner);

  fake_ao_rti_.SyncCall([](FakeAoRtiNamespace* ns) {
    ns->fake_ao_rti_regs.SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET,
                                               0xffffffffu);
    ns->fake_ao_rti_regs.SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET,
                                               0xffffffffu);
  });
  ASSERT_EQ(ZX_OK, decoder->IncrementPowerRef());
  fake_ao_rti_.SyncCall(
      [](FakeAoRtiNamespace* ns) { ns->fake_ao_rti_regs.InjectNextWriteError(ZX_ERR_IO); });

  EXPECT_EQ(ZX_ERR_IO, decoder->DecrementPowerRef());
  EXPECT_EQ(~0u, DosMemPdVdec::Get().ReadFrom(fake_owner.mmio()->dosbus).reg_value());
  EXPECT_FALSE(fake_owner.enable_clock_state(ClockType::kGclkVdec));
  EXPECT_TRUE(fake_owner.clocks_gated());
  fake_ao_rti_.SyncCall([](FakeAoRtiNamespace* ns) {
    EXPECT_EQ(0xffffffffu, ns->fake_ao_rti_regs.GetRegister<uint32_t>(
                               aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET));
    EXPECT_EQ(
        ~aml_registers::VDEC_AO_RTI_VDEC1_ISO_G12_MASK,
        ns->fake_ao_rti_regs.GetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET));
  });
}

TEST_F(Vdec1UnitTest, PowerOffSleepWriteErrorStillGatesClocks) {
  FakeOwner fake_owner(mmio_.get());
  auto decoder = std::make_unique<Vdec1>(&fake_owner);

  fake_ao_rti_.SyncCall([](FakeAoRtiNamespace* ns) {
    ns->fake_ao_rti_regs.SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET,
                                               0xffffffffu);
    ns->fake_ao_rti_regs.SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET,
                                               0xffffffffu);
  });
  ASSERT_EQ(ZX_OK, decoder->IncrementPowerRef());
  fake_ao_rti_.SyncCall([](FakeAoRtiNamespace* ns) {
    ns->fake_ao_rti_regs.SetMask<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET, 0);
  });

  EXPECT_EQ(ZX_ERR_INVALID_ARGS, decoder->DecrementPowerRef());
  EXPECT_EQ(~0u, DosMemPdVdec::Get().ReadFrom(fake_owner.mmio()->dosbus).reg_value());
  EXPECT_FALSE(fake_owner.enable_clock_state(ClockType::kGclkVdec));
  EXPECT_TRUE(fake_owner.clocks_gated());
  fake_ao_rti_.SyncCall([](FakeAoRtiNamespace* ns) {
    EXPECT_EQ(0xffffffffu, ns->fake_ao_rti_regs.GetRegister<uint32_t>(
                               aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET));
    EXPECT_EQ(
        ~aml_registers::VDEC_AO_RTI_VDEC1_SLEEP_G12_MASK,
        ns->fake_ao_rti_regs.GetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET));
  });
}

class HevcDecUnitTest : public Vdec1UnitTest {
 public:
  void SetUp() override {
    ASSERT_NO_FATAL_FAILURE(Vdec1UnitTest::SetUp());
    zx::result hiu_client = fake_hiu_.SyncCall([](FakeHiuRegisters* ns) {
      ns->fake_hiu_regs.SetMask<uint32_t>(aml_registers::HHI_HEVC_CLK_CNTL_OFFSET,
                                          aml_registers::VDEC_HEVC_CLK_CNTL_MASK);
      return ns->fake_hiu_regs.Connect();
    });
    ASSERT_EQ(ZX_OK, hiu_client.status_value());
    zx::result hiu_regs = registers::Registers::Create(std::move(*hiu_client));
    ASSERT_EQ(ZX_OK, hiu_regs.status_value());
    hiubus_.emplace(std::move(*hiu_regs));
    mmio_->hiubus = &*hiubus_;
  }

  void TearDown() override {
    if (mmio_) {
      mmio_->hiubus = nullptr;
    }
    hiubus_.reset();
    fake_hiu_.reset();
    Vdec1UnitTest::TearDown();
  }

 protected:
  async_patterns::TestDispatcherBound<FakeHiuRegisters> fake_hiu_{loop_.dispatcher(),
                                                                  std::in_place};
  std::optional<registers::Registers> hiubus_;
};

TEST_F(HevcDecUnitTest, PowerOnG12B) {
  FakeOwner fake_owner(mmio_.get());
  fake_owner.set_device_type(DeviceType::kG12B);
  auto decoder = std::make_unique<HevcDec>(&fake_owner);

  fake_ao_rti_.SyncCall([](FakeAoRtiNamespace* ns) {
    ns->fake_ao_rti_regs.SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET,
                                               0xffffffffu);
    ns->fake_ao_rti_regs.SetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET,
                                               0xffffffffu);
  });
  {
    PowerReference power_ref(decoder.get());
    ASSERT_TRUE(power_ref.is_valid());
    fake_ao_rti_.SyncCall([](FakeAoRtiNamespace* ns) {
      EXPECT_EQ(
          ~aml_registers::VDEC_AO_RTI_HEVC_SLEEP_G12_MASK,
          ns->fake_ao_rti_regs.GetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET));
      EXPECT_EQ(
          ~aml_registers::VDEC_AO_RTI_HEVC_ISO_G12_MASK,
          ns->fake_ao_rti_regs.GetRegister<uint32_t>(aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET));
    });
    EXPECT_FALSE(fake_owner.clocks_gated());
  }
  EXPECT_TRUE(fake_owner.clocks_gated());
  fake_ao_rti_.SyncCall([](FakeAoRtiNamespace* ns) {
    EXPECT_EQ(0xffffffffu, ns->fake_ao_rti_regs.GetRegister<uint32_t>(
                               aml_registers::AO_RTI_GEN_PWR_SLEEP0_OFFSET));
    EXPECT_EQ(0xffffffffu, ns->fake_ao_rti_regs.GetRegister<uint32_t>(
                               aml_registers::AO_RTI_GEN_PWR_ISO0_OFFSET));
  });
}

}  // namespace test
}  // namespace amlogic_decoder
