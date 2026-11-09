// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/fpromise/single_threaded_executor.h>
#include <lib/sync/cpp/completion.h>

#include <atomic>

#include <fbl/unaligned.h>

#include "src/devices/block/drivers/ufs/device_manager.h"
#include "src/devices/block/drivers/ufs/registers.h"
#include "unit-lib.h"

namespace ufs {
using namespace ufs_mock_device;

class InitTest : public UfsTest {
 public:
  void SetUp() override { InitMockDevice(); }
};

TEST_F(InitTest, Basic) { ASSERT_NO_FATAL_FAILURE(StartDriver()); }

TEST_F(InitTest, DeviceNotFound) {
  // Override kDmeLinkStartUp handler to complete without setting device_present.
  mock_device_.GetUicCmdProcessor().SetHook(
      UicCommandOpcode::kDmeLinkStartUp,
      [](ufs_mock_device::UfsMockDevice&, uint32_t, uint32_t, uint32_t) {});

  TestUfs::SetMockDevice(&mock_device_);

  zx::result result = driver_test().StartDriverWithCustomStartArgs([&](fdf::DriverStartArgs& args) {
    ufs_config::Config fake_config;
    fake_config.enable_suspend() = false;
    fake_config.storage_power_management_enabled() = false;
    args.config(fake_config.ToVmo());
  });
  ASSERT_TRUE(result.is_error());
  ASSERT_EQ(result.status_value(), ZX_ERR_NOT_FOUND);
}

TEST_F(InitTest, LinkStartupFailure) {
  // Override kDmeLinkStartUp handler to always fail.
  mock_device_.GetUicCmdProcessor().SetHook(
      UicCommandOpcode::kDmeLinkStartUp,
      [](ufs_mock_device::UfsMockDevice& mock_device, uint32_t, uint32_t, uint32_t) {
        UicCommandArgument2Reg::Get()
            .ReadFrom(mock_device.GetRegisters())
            .set_result_code(UicCommandArgument2Reg::GenericErrorCode::kFailure)
            .WriteTo(mock_device.GetRegisters());
      });

  TestUfs::SetMockDevice(&mock_device_);

  zx::result result = driver_test().StartDriverWithCustomStartArgs([&](fdf::DriverStartArgs& args) {
    ufs_config::Config fake_config;
    fake_config.enable_suspend() = false;
    fake_config.storage_power_management_enabled() = false;
    args.config(fake_config.ToVmo());
  });
  ASSERT_TRUE(result.is_error());
  ASSERT_EQ(result.status_value(), ZX_ERR_INTERNAL);
}

TEST_F(InitTest, GetControllerDescriptor) {
  ASSERT_NO_FATAL_FAILURE(StartDriver());

  EXPECT_EQ(dut_->GetDeviceManager().GetDeviceDescriptor().bLength, sizeof(DeviceDescriptor));
  EXPECT_EQ(dut_->GetDeviceManager().GetDeviceDescriptor().bDescriptorIDN,
            static_cast<uint8_t>(DescriptorType::kDevice));
  EXPECT_EQ(dut_->GetDeviceManager().GetDeviceDescriptor().bDeviceSubClass, 0x01);
  EXPECT_EQ(dut_->GetDeviceManager().GetDeviceDescriptor().bNumberWLU, 0x04);
  EXPECT_EQ(dut_->GetDeviceManager().GetDeviceDescriptor().bInitPowerMode, 0x01);
  EXPECT_EQ(dut_->GetDeviceManager().GetDeviceDescriptor().bHighPriorityLUN, 0x7F);
  EXPECT_EQ(dut_->GetDeviceManager().GetDeviceDescriptor().wSpecVersion, htobe16(0x0310));
  EXPECT_EQ(dut_->GetDeviceManager().GetDeviceDescriptor().bUD0BaseOffset, 0x16);
  EXPECT_EQ(dut_->GetDeviceManager().GetDeviceDescriptor().bUDConfigPLength, 0x1A);

  EXPECT_EQ(dut_->GetDeviceManager().GetGeometryDescriptor().bLength, sizeof(GeometryDescriptor));
  EXPECT_EQ(dut_->GetDeviceManager().GetGeometryDescriptor().bDescriptorIDN,
            static_cast<uint8_t>(DescriptorType::kGeometry));
  EXPECT_EQ(fbl::UnalignedLoad<uint64_t>(
                &dut_->GetDeviceManager().GetGeometryDescriptor().qTotalRawDeviceCapacity),
            htobe64(kMockTotalDeviceCapacity >> 9));
  EXPECT_EQ(dut_->GetDeviceManager().GetGeometryDescriptor().bMaxNumberLU, 0x01);
}

TEST_F(InitTest, AddLogicalUnits) {
  constexpr uint8_t kDefualtLunCount = 1;
  constexpr uint8_t kMaxLunCount = 8;

  for (uint8_t lun = kDefualtLunCount; lun < kMaxLunCount; ++lun) {
    mock_device_.AddLun(lun);
  }

  ASSERT_NO_FATAL_FAILURE(StartDriver());
  ASSERT_EQ(dut_->GetLogicalUnitCount(), kMaxLunCount);
}

TEST_F(InitTest, LogicalUnitBlockInfo) {
  ASSERT_NO_FATAL_FAILURE(StartDriver());

  scsi::BlockDevice* block_device = nullptr;
  while (true) {
    {
      std::lock_guard<std::mutex> lock(dut_->lock());
      if (!dut_->block_devs().empty() && dut_->block_devs().contains(0) &&
          !dut_->block_devs().at(0).empty()) {
        block_device = dut_->block_devs().at(0).at(0).get();
        break;
      }
    }
    zx::nanosleep(zx::deadline_after(zx::msec(1)));
  }

  ASSERT_EQ(block_device->block_size_bytes(), kMockBlockSize);
  ASSERT_EQ(block_device->block_count(), kMockTotalDeviceCapacity / kMockBlockSize);
}

TEST_F(InitTest, UnitAttentionClear) {
  mock_device_.SetUnitAttention(true);
  ASSERT_NO_FATAL_FAILURE(StartDriver());
}

TEST_F(InitTest, Inspect) {
  ASSERT_NO_FATAL_FAILURE(StartDriver());

  fpromise::result<inspect::Hierarchy> hierarchy =
      fpromise::run_single_threaded(inspect::ReadFromInspector(dut_->inspect()));
  ASSERT_TRUE(hierarchy.is_ok());
  const auto* ufs = hierarchy.value().GetByPath({"ufs"});
  ASSERT_NE(ufs, nullptr);

  for (const char* prop_name :
       {"block.read.count", "block.write.count", "block.flush.count", "block.trim.count",
        "block.read.kib", "block.write.kib", "block.flush.kib", "block.trim.kib"}) {
    auto prop = ufs->node().get_property<inspect::UintPropertyValue>(prop_name);
    ASSERT_NE(prop, nullptr);
    EXPECT_EQ(prop->value(), 0U);
  }

  const auto* version = ufs->GetByPath({"version"});
  ASSERT_NE(version, nullptr);
  auto major_version =
      version->node().get_property<inspect::UintPropertyValue>("major_version_number");
  ASSERT_NE(major_version, nullptr);
  EXPECT_EQ(major_version->value(), kMajorVersion);
  auto minor_version =
      version->node().get_property<inspect::UintPropertyValue>("minor_version_number");
  ASSERT_NE(minor_version, nullptr);
  EXPECT_EQ(minor_version->value(), kMinorVersion);
  auto version_suffix = version->node().get_property<inspect::UintPropertyValue>("version_suffix");
  ASSERT_NE(version_suffix, nullptr);
  EXPECT_EQ(version_suffix->value(), kVersionSuffix);

  const auto* controller = ufs->GetByPath({"controller"});
  ASSERT_NE(controller, nullptr);
  auto logical_unit_count =
      controller->node().get_property<inspect::UintPropertyValue>("logical_unit_count");
  ASSERT_NE(logical_unit_count, nullptr);
  EXPECT_EQ(logical_unit_count->value(), 1U);
  auto reference_clock =
      controller->node().get_property<inspect::StringPropertyValue>("reference_clock");
  ASSERT_NE(reference_clock, nullptr);
  EXPECT_EQ(reference_clock->value(), "38.4 MHz");

  const auto* attributes = controller->GetByPath({"attributes"});
  ASSERT_NE(attributes, nullptr);
  auto boot_lun_enabled = attributes->node().get_property<inspect::UintPropertyValue>("bBootLunEn");
  ASSERT_NE(boot_lun_enabled, nullptr);
  EXPECT_EQ(boot_lun_enabled->value(), 0x01U);

  const auto* unipro = controller->GetByPath({"unipro"});
  ASSERT_NE(unipro, nullptr);
  auto local_version = unipro->node().get_property<inspect::UintPropertyValue>("local_version");
  ASSERT_NE(local_version, nullptr);
  EXPECT_EQ(local_version->value(), kUniproVersion);
}

class ReferenceClockTest : public InitTest {
 public:
  void SetUp() override {
    InitTest::SetUp();
    mock_device_.GetQueryRequestProcessor().SetHook(
        QueryOpcode::kWriteAttribute,
        [this](UfsMockDevice& mock_device, QueryRequestUpiuData& req_upiu,
               QueryResponseUpiuData& rsp_upiu) {
          if (req_upiu.idn == static_cast<uint8_t>(Attributes::bRefClkFreq)) {
            reference_clock_writes_.fetch_add(1);
          }
          return mock_device_.GetQueryRequestProcessor().DefaultWriteAttributeHandler(
              mock_device, req_upiu, rsp_upiu);
        });
  }

 protected:
  static constexpr uint32_t kRefClk19_2MHz =
      static_cast<uint32_t>(AttributeReferenceClock::k19_2MHz);
  static constexpr uint32_t kRefClk38_4MHz =
      static_cast<uint32_t>(AttributeReferenceClock::k38_4MHz);

  std::atomic<uint32_t> reference_clock_writes_{0};
};

// bRefClkFreq is a persistent attribute whose writes may be slow, so it is only written when the
// device reports a different frequency than the one the host provides.
TEST_F(ReferenceClockTest, WrittenWhenDifferent) {
  mock_device_.SetAttribute(Attributes::bRefClkFreq, kRefClk19_2MHz);
  ASSERT_NO_FATAL_FAILURE(StartDriver());
  EXPECT_EQ(reference_clock_writes_.load(), 1u);
  EXPECT_EQ(mock_device_.GetAttribute(Attributes::bRefClkFreq), kRefClk38_4MHz);
}

TEST_F(ReferenceClockTest, NotWrittenWhenUnchanged) {
  mock_device_.SetAttribute(Attributes::bRefClkFreq, kRefClk38_4MHz);
  ASSERT_NO_FATAL_FAILURE(StartDriver());
  EXPECT_EQ(reference_clock_writes_.load(), 0u);
  EXPECT_EQ(mock_device_.GetAttribute(Attributes::bRefClkFreq), kRefClk38_4MHz);
}

TEST_F(ReferenceClockTest, WrittenWhenReadFails) {
  mock_device_.SetAttribute(Attributes::bRefClkFreq, kRefClk38_4MHz);
  mock_device_.GetQueryRequestProcessor().SetHook(
      QueryOpcode::kReadAttribute,
      [this](UfsMockDevice& mock_device, QueryRequestUpiuData& req_upiu,
             QueryResponseUpiuData& rsp_upiu) {
        if (req_upiu.idn == static_cast<uint8_t>(Attributes::bRefClkFreq)) {
          rsp_upiu.header.response = UpiuHeaderResponseCode::kTargetFailure;  // Error injection
          return ZX_OK;
        }
        return mock_device_.GetQueryRequestProcessor().DefaultReadAttributeHandler(
            mock_device, req_upiu, rsp_upiu);
      });
  ASSERT_NO_FATAL_FAILURE(StartDriver());
  EXPECT_EQ(reference_clock_writes_.load(), 1u);
}

TEST_F(InitTest, WriteBoosterIsSupportedSharedBuffer) {
  // Shared buffer Type
  mock_device_.GetDeviceDesc().bWriteBoosterBufferType =
      static_cast<uint8_t>(WriteBoosterBufferType::kSharedBuffer);
  mock_device_.GetDeviceDesc().dNumSharedWriteBoosterBufferAllocUnits = betoh32(1);
  ASSERT_NO_FATAL_FAILURE(StartDriver());
  ASSERT_TRUE(dut_->GetDeviceManager().IsWriteBoosterEnabled());
}

TEST_F(InitTest, WriteBoosterIsSupportedDedicatedBuffer) {
  // LU dedicated buffer Type
  mock_device_.GetDeviceDesc().bWriteBoosterBufferType =
      static_cast<uint8_t>(WriteBoosterBufferType::kLuDedicatedBuffer);
  mock_device_.GetLogicalUnit(0).GetUnitDesc().dLUNumWriteBoosterBufferAllocUnits = betoh32(1);
  ASSERT_NO_FATAL_FAILURE(StartDriver());
  ASSERT_TRUE(dut_->GetDeviceManager().IsWriteBoosterEnabled());
}

TEST_F(InitTest, WriteBoosterIsNotSupported) {
  // WriteBooster is not supported.
  ExtendedUfsFeaturesSupport ext_feature_support;
  ext_feature_support.set_writebooster_support(false);
  mock_device_.GetDeviceDesc().dExtendedUfsFeaturesSupport = ext_feature_support.value;
  ASSERT_NO_FATAL_FAILURE(StartDriver());
  ASSERT_FALSE(dut_->GetDeviceManager().IsWriteBoosterEnabled());
}

TEST_F(InitTest, WriteBoosterZeroAllocUnits) {
  // Zero alloc units
  mock_device_.GetDeviceDesc().bWriteBoosterBufferType =
      static_cast<uint8_t>(WriteBoosterBufferType::kLuDedicatedBuffer);
  mock_device_.GetLogicalUnit(0).GetUnitDesc().dLUNumWriteBoosterBufferAllocUnits = betoh32(0);
  ASSERT_NO_FATAL_FAILURE(StartDriver());
  ASSERT_FALSE(dut_->GetDeviceManager().IsWriteBoosterEnabled());
}

TEST_F(InitTest, WriteBoosterBufferLifeTime) {
  // Exceeds buffer life time
  mock_device_.SetAttribute(Attributes::bWBBufferLifeTimeEst, kExceededWriteBoosterBufferLifeTime);
  ASSERT_NO_FATAL_FAILURE(StartDriver());
  ASSERT_FALSE(dut_->GetDeviceManager().IsWriteBoosterEnabled());
}

TEST_F(InitTest, PowerOnWriteProtectEnable) {
  mock_device_.SetFlag(Flags::fPowerOnWPEn, true);
  ASSERT_NO_FATAL_FAILURE(StartDriver());
  ASSERT_TRUE(dut_->GetDeviceManager().IsPowerOnWritePotectEnabled());
}

TEST_F(InitTest, PowerOnWriteProtectDisable) {
  mock_device_.SetFlag(Flags::fPowerOnWPEn, false);
  ASSERT_NO_FATAL_FAILURE(StartDriver());
  ASSERT_FALSE(dut_->GetDeviceManager().IsPowerOnWritePotectEnabled());
}

TEST_F(InitTest, LogicalLunPowerOnWriteProtectEnable) {
  uint8_t lun = 0;
  mock_device_.SetFlag(Flags::fPowerOnWPEn, true);
  mock_device_.GetLogicalUnit(lun).GetUnitDesc().bLUWriteProtect =
      LUWriteProtect::kPowerOnWriteProtect;
  ASSERT_NO_FATAL_FAILURE(StartDriver());
  ASSERT_TRUE(dut_->GetDeviceManager().IsLogicalLunPowerOnWriteProtect());
}

TEST_F(InitTest, LogicalLunPowerOnWriteProtectDisable) {
  uint8_t lun = 0;
  mock_device_.SetFlag(Flags::fPowerOnWPEn, true);
  mock_device_.GetLogicalUnit(lun).GetUnitDesc().bLUWriteProtect = LUWriteProtect::kNoWriteProtect;
  ASSERT_NO_FATAL_FAILURE(StartDriver());
  ASSERT_FALSE(dut_->GetDeviceManager().IsLogicalLunPowerOnWriteProtect());
}

TEST_F(InitTest, CancelIrqOnInitFailure) {
  // Inject LinkStartUp failure so InitController() fails midway after registering IRQ handler
  mock_device_.GetUicCmdProcessor().SetHook(
      UicCommandOpcode::kDmeLinkStartUp,
      [](ufs_mock_device::UfsMockDevice& mock_device, uint32_t ucmdarg1, uint32_t ucmdarg2,
         uint32_t ucmdarg3) {});

  TestUfs::SetMockDevice(&mock_device_);

  zx::result result = driver_test().StartDriverWithCustomStartArgs([&](fdf::DriverStartArgs& args) {
    ufs_config::Config fake_config;
    fake_config.enable_suspend() = false;
    fake_config.storage_power_management_enabled() = false;
    args.config(fake_config.ToVmo());
  });
  ASSERT_TRUE(result.is_error());
}

TEST_F(InitTest, DispatcherShutdownSynchronization) {
  ASSERT_NO_FATAL_FAILURE(StartDriver());

  // Post tasks to the driver's worker dispatchers right before driver stop.
  // The worker dispatchers must execute these tasks and flush cleanly prior to/during shutdown.
  libsync::Completion io_done;
  async::PostTask(dut_->io_worker_dispatcher()->async_dispatcher(),
                  [&io_done] { io_done.Signal(); });

  libsync::Completion admin_done;
  async::PostTask(dut_->admin_worker_dispatcher()->async_dispatcher(),
                  [&admin_done] { admin_done.Signal(); });

  // Wait for posted tasks on worker dispatchers to execute cleanly (up to 60s).
  ASSERT_OK(io_done.Wait(zx::sec(60)));
  ASSERT_OK(admin_done.Wait(zx::sec(60)));
}

TEST_F(InitTest, AutoHibernateEnabled) {
  CapabilityReg::Get()
      .ReadFrom(mock_device_.GetRegisters())
      .set_auto_hibernation_support(true)
      .WriteTo(mock_device_.GetRegisters());
  ASSERT_NO_FATAL_FAILURE(StartDriver());

  auto ahit_reg = AutoHibernateIdleTimerReg::Get().ReadFrom(&dut_->GetMmio());
  EXPECT_EQ(ahit_reg.timer_scale(), AutoHibernateIdleTimerReg::Scale::k1us);
  EXPECT_EQ(ahit_reg.timer_value(), 1000u);
}

TEST_F(InitTest, AutoHibernateDisabledByConfig) {
  CapabilityReg::Get()
      .ReadFrom(mock_device_.GetRegisters())
      .set_auto_hibernation_support(true)
      .WriteTo(mock_device_.GetRegisters());

  TestUfs::SetMockDevice(&mock_device_);

  zx::result result = driver_test().StartDriverWithCustomStartArgs([&](fdf::DriverStartArgs& args) {
    ufs_config::Config fake_config;
    fake_config.enable_suspend() = false;
    fake_config.storage_power_management_enabled() = false;
    fake_config.enable_auto_hibernate() = false;
    fake_config.auto_hibernate_timer_us() = 1000;
    args.config(fake_config.ToVmo());
  });
  ASSERT_OK(result);
  dut_ = driver_test().driver();

  auto ahit_reg = AutoHibernateIdleTimerReg::Get().ReadFrom(&dut_->GetMmio());
  EXPECT_EQ(ahit_reg.timer_value(), 0u);
}

TEST_F(InitTest, AutoHibernateCustomTimerConfig) {
  CapabilityReg::Get()
      .ReadFrom(mock_device_.GetRegisters())
      .set_auto_hibernation_support(true)
      .WriteTo(mock_device_.GetRegisters());

  TestUfs::SetMockDevice(&mock_device_);

  zx::result result = driver_test().StartDriverWithCustomStartArgs([&](fdf::DriverStartArgs& args) {
    ufs_config::Config fake_config;
    fake_config.enable_suspend() = false;
    fake_config.storage_power_management_enabled() = false;
    fake_config.enable_auto_hibernate() = true;
    fake_config.auto_hibernate_timer_us() = 50000;
    args.config(fake_config.ToVmo());
  });
  ASSERT_OK(result);
  dut_ = driver_test().driver();

  auto ahit_reg = AutoHibernateIdleTimerReg::Get().ReadFrom(&dut_->GetMmio());
  EXPECT_EQ(ahit_reg.timer_scale(), AutoHibernateIdleTimerReg::Scale::k100us);
  EXPECT_EQ(ahit_reg.timer_value(), 500u);
}

TEST_F(InitTest, AutoHibernateNotSupported) {
  CapabilityReg::Get()
      .ReadFrom(mock_device_.GetRegisters())
      .set_auto_hibernation_support(false)
      .WriteTo(mock_device_.GetRegisters());
  ASSERT_NO_FATAL_FAILURE(StartDriver());

  auto ahit_reg = AutoHibernateIdleTimerReg::Get().ReadFrom(&dut_->GetMmio());
  EXPECT_EQ(ahit_reg.timer_value(), 0u);
}

TEST_F(InitTest, AutoHibernateQemuQuirk) {
  CapabilityReg::Get()
      .ReadFrom(mock_device_.GetRegisters())
      .set_auto_hibernation_support(true)
      .WriteTo(mock_device_.GetRegisters());
  driver_test().RunInEnvironmentTypeContext([](Environment& env) {
    constexpr uint16_t kRedHatVendorId = 0x1b36;
    constexpr uint16_t kQemuUfsHostController = 0x0013;
    env.pci_server().SetDeviceInfo({
        .vendor_id = kRedHatVendorId,
        .device_id = kQemuUfsHostController,
    });
  });
  ASSERT_NO_FATAL_FAILURE(StartDriver());

  auto ahit_reg = AutoHibernateIdleTimerReg::Get().ReadFrom(&dut_->GetMmio());
  EXPECT_EQ(ahit_reg.timer_value(), 0u);
}

TEST_F(InitTest, CommandTimeoutConfig) {
  TestUfs::SetMockDevice(&mock_device_);

  zx::result result = driver_test().StartDriverWithCustomStartArgs([&](fdf::DriverStartArgs& args) {
    ufs_config::Config fake_config;
    fake_config.enable_suspend() = false;
    fake_config.storage_power_management_enabled() = false;
    fake_config.enable_auto_hibernate() = false;
    fake_config.command_timeout_sec() = 15;
    args.config(fake_config.ToVmo());
  });
  ASSERT_OK(result);
  dut_ = driver_test().driver();

  EXPECT_EQ(dut_->GetTransferRequestProcessor().GetTimeout(), zx::sec(15));
  EXPECT_EQ(dut_->GetTaskManagementRequestProcessor().GetTimeout(), zx::sec(15));
}

TEST_F(InitTest, UniproTimingQuirksSamsungDevice) {
  mock_device_.GetDeviceDesc().wManufacturerID = htobe16(kSamsungManufacturerId);

  struct DmeSetRecord {
    bool peer = false;
    uint32_t attr = 0;
    uint32_t value = 0;
  };
  std::vector<DmeSetRecord> set_records;
  uint32_t persisted_hibern8_time = 1;
  uint32_t hibern8_time_gets = 0;

  // Both host and peer start at 200 us (2 * 100 us); the quirk must raise peer PA_TActivate above
  // host PA_TActivate and add 1 unit of PA_Hibern8Time margin.
  mock_device_.GetUicCmdProcessor().SetHook(
      UicCommandOpcode::kDmeGet,
      [&](UfsMockDevice& mock_device, uint32_t ucmdarg1, uint32_t ucmdarg2, uint32_t ucmdarg3) {
        const uint32_t attr = UicCommandArgument1Reg::Get().FromValue(ucmdarg1).mib_attribute();
        if (attr == PA_TActivate) {
          UicCommandArgument3Reg::Get().FromValue(2).WriteTo(mock_device.GetRegisters());
          return;
        }
        if (attr == PA_Granularity) {
          UicCommandArgument3Reg::Get().FromValue(6).WriteTo(mock_device.GetRegisters());
          return;
        }
        if (attr == PA_Hibern8Time) {
          ++hibern8_time_gets;
          UicCommandArgument3Reg::Get()
              .FromValue(persisted_hibern8_time)
              .WriteTo(mock_device.GetRegisters());
          return;
        }
        UicCmdProcessor::DefaultDmeGetHandler(mock_device, ucmdarg1, ucmdarg2, ucmdarg3);
      });
  mock_device_.GetUicCmdProcessor().SetHook(
      UicCommandOpcode::kDmePeerGet,
      [](UfsMockDevice& mock_device, uint32_t ucmdarg1, uint32_t ucmdarg2, uint32_t ucmdarg3) {
        const uint32_t attr = UicCommandArgument1Reg::Get().FromValue(ucmdarg1).mib_attribute();
        if (attr == PA_TActivate) {
          UicCommandArgument3Reg::Get().FromValue(2).WriteTo(mock_device.GetRegisters());
          return;
        }
        if (attr == PA_Granularity) {
          UicCommandArgument3Reg::Get().FromValue(6).WriteTo(mock_device.GetRegisters());
          return;
        }
        UicCmdProcessor::DefaultDmePeerGetHandler(mock_device, ucmdarg1, ucmdarg2, ucmdarg3);
      });
  mock_device_.GetUicCmdProcessor().SetHook(
      UicCommandOpcode::kDmeSet,
      [&](UfsMockDevice& mock_device, uint32_t ucmdarg1, uint32_t ucmdarg2, uint32_t ucmdarg3) {
        const uint32_t attr = UicCommandArgument1Reg::Get().FromValue(ucmdarg1).mib_attribute();
        if (attr == PA_TActivate || attr == PA_Hibern8Time) {
          if (attr == PA_Hibern8Time) {
            persisted_hibern8_time = ucmdarg3;
          }
          set_records.push_back({.peer = false, .attr = attr, .value = ucmdarg3});
        }
        UicCmdProcessor::DefaultDmeSetHandler(mock_device, ucmdarg1, ucmdarg2, ucmdarg3);
      });
  mock_device_.GetUicCmdProcessor().SetHook(
      UicCommandOpcode::kDmePeerSet,
      [&](UfsMockDevice& mock_device, uint32_t ucmdarg1, uint32_t ucmdarg2, uint32_t ucmdarg3) {
        const uint32_t attr = UicCommandArgument1Reg::Get().FromValue(ucmdarg1).mib_attribute();
        set_records.push_back({.peer = true, .attr = attr, .value = ucmdarg3});
        UicCmdProcessor::DefaultDmePeerSetHandler(mock_device, ucmdarg1, ucmdarg2, ucmdarg3);
      });

  ASSERT_NO_FATAL_FAILURE(StartDriver());

  ASSERT_EQ(set_records.size(), 2u);
  EXPECT_TRUE(set_records[0].peer);
  EXPECT_EQ(set_records[0].attr, PA_TActivate);
  EXPECT_EQ(set_records[0].value, 3u);
  EXPECT_FALSE(set_records[1].peer);
  EXPECT_EQ(set_records[1].attr, PA_Hibern8Time);
  EXPECT_EQ(set_records[1].value, 2u);
  EXPECT_EQ(hibern8_time_gets, 1u);

  // Repeated RestoreDeviceAndLinkConfig() calls must set PA_Hibern8Time idempotently to 2 (from
  // the cached initial baseline) without re-reading or incrementing it further.
  ASSERT_OK(dut_->GetDeviceManager().RestoreDeviceAndLinkConfig());
  ASSERT_EQ(set_records.size(), 4u);
  EXPECT_EQ(set_records[3].attr, PA_Hibern8Time);
  EXPECT_EQ(set_records[3].value, 2u);
  EXPECT_EQ(hibern8_time_gets, 1u);

  // A failing quirk DME_PEER_SET fails the restore (so resume retries) instead of continuing with
  // a link that lacks the Hibern8 exit margin; PA_Hibern8Time is not touched afterwards.
  mock_device_.GetUicCmdProcessor().SetHook(
      UicCommandOpcode::kDmePeerSet,
      [](UfsMockDevice& mock_device, uint32_t ucmdarg1, uint32_t ucmdarg2, uint32_t ucmdarg3) {
        UicCommandArgument2Reg::Get()
            .FromValue(0)
            .set_result_code(UicCommandArgument2Reg::GenericErrorCode::kFailure)
            .WriteTo(mock_device.GetRegisters());
      });
  EXPECT_TRUE(dut_->GetDeviceManager().RestoreDeviceAndLinkConfig().is_error());
  EXPECT_EQ(set_records.size(), 4u);

  // Inspect still reports the values from the last successful configuration.
  fpromise::result<inspect::Hierarchy> hierarchy =
      fpromise::run_single_threaded(inspect::ReadFromInspector(dut_->inspect()));
  ASSERT_TRUE(hierarchy.is_ok());
  const auto* unipro = hierarchy.value().GetByPath({"ufs", "controller", "unipro"});
  ASSERT_NE(unipro, nullptr);
  EXPECT_EQ(unipro->node().get_property<inspect::UintPropertyValue>("host_t_activate")->value(),
            2u);
  EXPECT_EQ(unipro->node().get_property<inspect::UintPropertyValue>("device_t_activate")->value(),
            3u);
  EXPECT_EQ(unipro->node().get_property<inspect::UintPropertyValue>("host_hibern8_time")->value(),
            2u);
  EXPECT_TRUE(
      unipro->node().get_property<inspect::BoolPropertyValue>("peer_pa_tactivate_quirk")->value());
  EXPECT_TRUE(unipro->node()
                  .get_property<inspect::BoolPropertyValue>("host_pa_hibern8time_quirk")
                  ->value());
}

TEST_F(InitTest, UniproTimingQuirksMixedGranularityAndUnitAwareComparison) {
  mock_device_.GetDeviceDesc().wManufacturerID = htobe16(kSamsungManufacturerId);

  // Host PA_TActivate = 2 with gran 1 (1 us -> 2 us), Peer PA_TActivate = 1 with gran 6
  // (100 us -> 100 us). Raw 2 > 1, but 2 us < 100 us, so peer PA_TActivate must NOT be modified
  // during StartDriver().
  uint32_t host_t_activate_val = 2;
  const uint32_t host_gran_val = 1;  // 1 us
  const uint32_t peer_t_activate_val = 1;
  const uint32_t peer_gran_val = 6;  // 100 us
  std::vector<uint32_t> peer_tactivate_sets;
  std::vector<uint32_t> host_hibern8_sets;

  mock_device_.GetUicCmdProcessor().SetHook(
      UicCommandOpcode::kDmeGet,
      [&](UfsMockDevice& mock_device, uint32_t ucmdarg1, uint32_t ucmdarg2, uint32_t ucmdarg3) {
        const uint32_t attr = UicCommandArgument1Reg::Get().FromValue(ucmdarg1).mib_attribute();
        if (attr == PA_TActivate) {
          UicCommandArgument3Reg::Get()
              .FromValue(host_t_activate_val)
              .WriteTo(mock_device.GetRegisters());
          return;
        }
        if (attr == PA_Granularity) {
          UicCommandArgument3Reg::Get()
              .FromValue(host_gran_val)
              .WriteTo(mock_device.GetRegisters());
          return;
        }
        if (attr == PA_Hibern8Time) {
          UicCommandArgument3Reg::Get().FromValue(4).WriteTo(mock_device.GetRegisters());
          return;
        }
        UicCmdProcessor::DefaultDmeGetHandler(mock_device, ucmdarg1, ucmdarg2, ucmdarg3);
      });
  mock_device_.GetUicCmdProcessor().SetHook(
      UicCommandOpcode::kDmePeerGet,
      [&](UfsMockDevice& mock_device, uint32_t ucmdarg1, uint32_t ucmdarg2, uint32_t ucmdarg3) {
        const uint32_t attr = UicCommandArgument1Reg::Get().FromValue(ucmdarg1).mib_attribute();
        if (attr == PA_TActivate) {
          UicCommandArgument3Reg::Get()
              .FromValue(peer_t_activate_val)
              .WriteTo(mock_device.GetRegisters());
          return;
        }
        if (attr == PA_Granularity) {
          UicCommandArgument3Reg::Get()
              .FromValue(peer_gran_val)
              .WriteTo(mock_device.GetRegisters());
          return;
        }
        UicCmdProcessor::DefaultDmePeerGetHandler(mock_device, ucmdarg1, ucmdarg2, ucmdarg3);
      });
  mock_device_.GetUicCmdProcessor().SetHook(
      UicCommandOpcode::kDmeSet,
      [&](UfsMockDevice& mock_device, uint32_t ucmdarg1, uint32_t ucmdarg2, uint32_t ucmdarg3) {
        if (UicCommandArgument1Reg::Get().FromValue(ucmdarg1).mib_attribute() == PA_Hibern8Time) {
          host_hibern8_sets.push_back(ucmdarg3);
        }
        UicCmdProcessor::DefaultDmeSetHandler(mock_device, ucmdarg1, ucmdarg2, ucmdarg3);
      });
  mock_device_.GetUicCmdProcessor().SetHook(
      UicCommandOpcode::kDmePeerSet,
      [&](UfsMockDevice& mock_device, uint32_t ucmdarg1, uint32_t ucmdarg2, uint32_t ucmdarg3) {
        if (UicCommandArgument1Reg::Get().FromValue(ucmdarg1).mib_attribute() == PA_TActivate) {
          peer_tactivate_sets.push_back(ucmdarg3);
        }
        UicCmdProcessor::DefaultDmePeerSetHandler(mock_device, ucmdarg1, ucmdarg2, ucmdarg3);
      });

  ASSERT_NO_FATAL_FAILURE(StartDriver());
  EXPECT_TRUE(peer_tactivate_sets.empty());
  ASSERT_EQ(host_hibern8_sets.size(), 1u);
  EXPECT_EQ(host_hibern8_sets[0], 5u);

  // Mixed granularity where host = 128 * 1 us (128 us) > peer = 1 * 100 us (100 us) ->
  // new peer PA_TActivate = (128 / 100) + 1 = 2 (200 us > 128 us).
  host_t_activate_val = 128;
  ASSERT_OK(dut_->GetDeviceManager().RestoreDeviceAndLinkConfig());
  ASSERT_EQ(peer_tactivate_sets.size(), 1u);
  EXPECT_EQ(peer_tactivate_sets[0], 2u);
  ASSERT_EQ(host_hibern8_sets.size(), 2u);
  EXPECT_EQ(host_hibern8_sets[1], 5u);
}

TEST_F(InitTest, UniproTimingQuirksGoogleHostAndSamsungDevice) {
  HostControllerProdManufIdReg::Get()
      .FromValue(0)
      .set_manufacturer_id(kGoogleManufacturerId)
      .WriteTo(mock_device_.GetRegisters());
  mock_device_.GetDeviceDesc().wManufacturerID = htobe16(kSamsungManufacturerId);

  struct DmeSetRecord {
    bool peer = false;
    uint32_t attr = 0;
    uint32_t value = 0;
  };
  std::vector<DmeSetRecord> set_records;
  uint32_t persisted_host_t_activate = 1;
  uint32_t persisted_peer_t_activate = 2;
  uint32_t persisted_hibern8_time = 1;

  // Host starts at 100 us (1 * 100 us) and peer starts at 200 us (2 * 100 us). The Google host
  // quirk must increment local PA_TActivate to 200 us first so the Samsung device quirk then
  // observes host == peer and raises peer PA_TActivate to 300 us (3 * 100 us).
  mock_device_.GetUicCmdProcessor().SetHook(
      UicCommandOpcode::kDmeGet,
      [&](UfsMockDevice& mock_device, uint32_t ucmdarg1, uint32_t ucmdarg2, uint32_t ucmdarg3) {
        const uint32_t attr = UicCommandArgument1Reg::Get().FromValue(ucmdarg1).mib_attribute();
        if (attr == PA_TActivate) {
          UicCommandArgument3Reg::Get()
              .FromValue(persisted_host_t_activate)
              .WriteTo(mock_device.GetRegisters());
          return;
        }
        if (attr == PA_Granularity) {
          UicCommandArgument3Reg::Get().FromValue(6).WriteTo(mock_device.GetRegisters());
          return;
        }
        if (attr == PA_Hibern8Time) {
          UicCommandArgument3Reg::Get()
              .FromValue(persisted_hibern8_time)
              .WriteTo(mock_device.GetRegisters());
          return;
        }
        UicCmdProcessor::DefaultDmeGetHandler(mock_device, ucmdarg1, ucmdarg2, ucmdarg3);
      });
  mock_device_.GetUicCmdProcessor().SetHook(
      UicCommandOpcode::kDmePeerGet,
      [&](UfsMockDevice& mock_device, uint32_t ucmdarg1, uint32_t ucmdarg2, uint32_t ucmdarg3) {
        const uint32_t attr = UicCommandArgument1Reg::Get().FromValue(ucmdarg1).mib_attribute();
        if (attr == PA_TActivate) {
          UicCommandArgument3Reg::Get()
              .FromValue(persisted_peer_t_activate)
              .WriteTo(mock_device.GetRegisters());
          return;
        }
        if (attr == PA_Granularity) {
          UicCommandArgument3Reg::Get().FromValue(6).WriteTo(mock_device.GetRegisters());
          return;
        }
        UicCmdProcessor::DefaultDmePeerGetHandler(mock_device, ucmdarg1, ucmdarg2, ucmdarg3);
      });
  mock_device_.GetUicCmdProcessor().SetHook(
      UicCommandOpcode::kDmeSet,
      [&](UfsMockDevice& mock_device, uint32_t ucmdarg1, uint32_t ucmdarg2, uint32_t ucmdarg3) {
        const uint32_t attr = UicCommandArgument1Reg::Get().FromValue(ucmdarg1).mib_attribute();
        if (attr == PA_TActivate) {
          persisted_host_t_activate = ucmdarg3;
          set_records.push_back({.peer = false, .attr = attr, .value = ucmdarg3});
        } else if (attr == PA_Hibern8Time) {
          persisted_hibern8_time = ucmdarg3;
          set_records.push_back({.peer = false, .attr = attr, .value = ucmdarg3});
        }
        UicCmdProcessor::DefaultDmeSetHandler(mock_device, ucmdarg1, ucmdarg2, ucmdarg3);
      });
  mock_device_.GetUicCmdProcessor().SetHook(
      UicCommandOpcode::kDmePeerSet,
      [&](UfsMockDevice& mock_device, uint32_t ucmdarg1, uint32_t ucmdarg2, uint32_t ucmdarg3) {
        const uint32_t attr = UicCommandArgument1Reg::Get().FromValue(ucmdarg1).mib_attribute();
        if (attr == PA_TActivate) {
          persisted_peer_t_activate = ucmdarg3;
        }
        set_records.push_back({.peer = true, .attr = attr, .value = ucmdarg3});
        UicCmdProcessor::DefaultDmePeerSetHandler(mock_device, ucmdarg1, ucmdarg2, ucmdarg3);
      });

  ASSERT_NO_FATAL_FAILURE(StartDriver());

  ASSERT_EQ(set_records.size(), 3u);
  EXPECT_FALSE(set_records[0].peer);
  EXPECT_EQ(set_records[0].attr, PA_TActivate);
  EXPECT_EQ(set_records[0].value, 2u);
  EXPECT_TRUE(set_records[1].peer);
  EXPECT_EQ(set_records[1].attr, PA_TActivate);
  EXPECT_EQ(set_records[1].value, 3u);
  EXPECT_FALSE(set_records[2].peer);
  EXPECT_EQ(set_records[2].attr, PA_Hibern8Time);
  EXPECT_EQ(set_records[2].value, 2u);

  // RestoreDeviceAndLinkConfig() must restore local PA_TActivate idempotently to 2 even if the
  // mock retains the previous value, and only adjust peer PA_TActivate when needed.
  persisted_peer_t_activate = 2;
  ASSERT_OK(dut_->GetDeviceManager().RestoreDeviceAndLinkConfig());
  ASSERT_EQ(set_records.size(), 6u);
  EXPECT_FALSE(set_records[3].peer);
  EXPECT_EQ(set_records[3].attr, PA_TActivate);
  EXPECT_EQ(set_records[3].value, 2u);
  EXPECT_TRUE(set_records[4].peer);
  EXPECT_EQ(set_records[4].attr, PA_TActivate);
  EXPECT_EQ(set_records[4].value, 3u);
  EXPECT_FALSE(set_records[5].peer);
  EXPECT_EQ(set_records[5].attr, PA_Hibern8Time);
  EXPECT_EQ(set_records[5].value, 2u);

  fpromise::result<inspect::Hierarchy> hierarchy =
      fpromise::run_single_threaded(inspect::ReadFromInspector(dut_->inspect()));
  ASSERT_TRUE(hierarchy.is_ok());
  const auto* unipro = hierarchy.value().GetByPath({"ufs", "controller", "unipro"});
  ASSERT_NE(unipro, nullptr);
  EXPECT_EQ(unipro->node().get_property<inspect::UintPropertyValue>("host_t_activate")->value(),
            2u);
  EXPECT_EQ(unipro->node().get_property<inspect::UintPropertyValue>("device_t_activate")->value(),
            3u);
}

namespace {

// Starts the driver with suspend disabled and returns the start result so tests can check that a
// timing-quirk DME failure aborts initialization.
template <typename DriverTest>
auto StartDriverExpectingResult(ufs_mock_device::UfsMockDevice& mock_device,
                                DriverTest& driver_test) {
  TestUfs::SetMockDevice(&mock_device);
  return driver_test.StartDriverWithCustomStartArgs([&](fdf::DriverStartArgs& args) {
    ufs_config::Config fake_config;
    fake_config.enable_suspend() = false;
    fake_config.storage_power_management_enabled() = false;
    args.config(fake_config.ToVmo());
  });
}

void FailDmeCommand(UfsMockDevice& mock_device) {
  UicCommandArgument2Reg::Get()
      .ReadFrom(mock_device.GetRegisters())
      .set_result_code(UicCommandArgument2Reg::GenericErrorCode::kFailure)
      .WriteTo(mock_device.GetRegisters());
}

}  // namespace

TEST_F(InitTest, UniproTimingQuirksGoogleHostOnly) {
  HostControllerProdManufIdReg::Get()
      .FromValue(0)
      .set_manufacturer_id(kGoogleManufacturerId)
      .WriteTo(mock_device_.GetRegisters());

  uint32_t persisted_host_t_activate = kTActivate;
  std::vector<uint32_t> host_tactivate_sets;
  uint32_t peer_sets = 0;
  uint32_t hibern8_sets = 0;
  mock_device_.GetUicCmdProcessor().SetHook(
      UicCommandOpcode::kDmeGet,
      [&](UfsMockDevice& mock_device, uint32_t ucmdarg1, uint32_t ucmdarg2, uint32_t ucmdarg3) {
        if (UicCommandArgument1Reg::Get().FromValue(ucmdarg1).mib_attribute() == PA_TActivate) {
          UicCommandArgument3Reg::Get()
              .FromValue(persisted_host_t_activate)
              .WriteTo(mock_device.GetRegisters());
          return;
        }
        UicCmdProcessor::DefaultDmeGetHandler(mock_device, ucmdarg1, ucmdarg2, ucmdarg3);
      });
  mock_device_.GetUicCmdProcessor().SetHook(
      UicCommandOpcode::kDmeSet,
      [&](UfsMockDevice& mock_device, uint32_t ucmdarg1, uint32_t ucmdarg2, uint32_t ucmdarg3) {
        const uint32_t attr = UicCommandArgument1Reg::Get().FromValue(ucmdarg1).mib_attribute();
        if (attr == PA_TActivate) {
          persisted_host_t_activate = ucmdarg3;
          host_tactivate_sets.push_back(ucmdarg3);
        } else if (attr == PA_Hibern8Time) {
          ++hibern8_sets;
        }
        UicCmdProcessor::DefaultDmeSetHandler(mock_device, ucmdarg1, ucmdarg2, ucmdarg3);
      });
  mock_device_.GetUicCmdProcessor().SetHook(
      UicCommandOpcode::kDmePeerSet,
      [&](UfsMockDevice& mock_device, uint32_t ucmdarg1, uint32_t ucmdarg2, uint32_t ucmdarg3) {
        if (UicCommandArgument1Reg::Get().FromValue(ucmdarg1).mib_attribute() == PA_TActivate) {
          ++peer_sets;
        }
        UicCmdProcessor::DefaultDmePeerSetHandler(mock_device, ucmdarg1, ucmdarg2, ucmdarg3);
      });

  ASSERT_NO_FATAL_FAILURE(StartDriver());
  ASSERT_EQ(host_tactivate_sets.size(), 1u);
  EXPECT_EQ(host_tactivate_sets[0], kTActivate + 1);

  // The mock keeps the incremented value, as hardware would without a PowerDown reset; the restore
  // must still program baseline + 1 rather than compounding the increment.
  ASSERT_OK(dut_->GetDeviceManager().RestoreDeviceAndLinkConfig());
  ASSERT_EQ(host_tactivate_sets.size(), 2u);
  EXPECT_EQ(host_tactivate_sets[1], kTActivate + 1);
  EXPECT_EQ(peer_sets, 0u);
  EXPECT_EQ(hibern8_sets, 0u);

  fpromise::result<inspect::Hierarchy> hierarchy =
      fpromise::run_single_threaded(inspect::ReadFromInspector(dut_->inspect()));
  ASSERT_TRUE(hierarchy.is_ok());
  const auto* unipro = hierarchy.value().GetByPath({"ufs", "controller", "unipro"});
  ASSERT_NE(unipro, nullptr);
  EXPECT_TRUE(
      unipro->node().get_property<inspect::BoolPropertyValue>("host_pa_tactivate_quirk")->value());
  EXPECT_FALSE(
      unipro->node().get_property<inspect::BoolPropertyValue>("peer_pa_tactivate_quirk")->value());
  EXPECT_FALSE(unipro->node()
                   .get_property<inspect::BoolPropertyValue>("host_pa_hibern8time_quirk")
                   ->value());
  EXPECT_EQ(unipro->node().get_property<inspect::UintPropertyValue>("host_t_activate")->value(),
            kTActivate + 1);
}

TEST_F(InitTest, UniproTimingQuirksInvalidGranularitySkipsPeerTuning) {
  mock_device_.GetDeviceDesc().wManufacturerID = htobe16(kSamsungManufacturerId);

  uint32_t peer_tactivate_sets = 0;
  std::vector<uint32_t> hibern8_sets;
  // PA_Granularity 7 is outside the UniPro 1..6 encoding, so the peer margin cannot be computed.
  mock_device_.GetUicCmdProcessor().SetHook(
      UicCommandOpcode::kDmePeerGet,
      [&](UfsMockDevice& mock_device, uint32_t ucmdarg1, uint32_t ucmdarg2, uint32_t ucmdarg3) {
        if (UicCommandArgument1Reg::Get().FromValue(ucmdarg1).mib_attribute() == PA_Granularity) {
          UicCommandArgument3Reg::Get().FromValue(7).WriteTo(mock_device.GetRegisters());
          return;
        }
        UicCmdProcessor::DefaultDmePeerGetHandler(mock_device, ucmdarg1, ucmdarg2, ucmdarg3);
      });
  mock_device_.GetUicCmdProcessor().SetHook(
      UicCommandOpcode::kDmeSet,
      [&](UfsMockDevice& mock_device, uint32_t ucmdarg1, uint32_t ucmdarg2, uint32_t ucmdarg3) {
        if (UicCommandArgument1Reg::Get().FromValue(ucmdarg1).mib_attribute() == PA_Hibern8Time) {
          hibern8_sets.push_back(ucmdarg3);
        }
        UicCmdProcessor::DefaultDmeSetHandler(mock_device, ucmdarg1, ucmdarg2, ucmdarg3);
      });
  mock_device_.GetUicCmdProcessor().SetHook(
      UicCommandOpcode::kDmePeerSet,
      [&](UfsMockDevice& mock_device, uint32_t ucmdarg1, uint32_t ucmdarg2, uint32_t ucmdarg3) {
        if (UicCommandArgument1Reg::Get().FromValue(ucmdarg1).mib_attribute() == PA_TActivate) {
          ++peer_tactivate_sets;
        }
        UicCmdProcessor::DefaultDmePeerSetHandler(mock_device, ucmdarg1, ucmdarg2, ucmdarg3);
      });

  ASSERT_NO_FATAL_FAILURE(StartDriver());
  EXPECT_EQ(peer_tactivate_sets, 0u);
  ASSERT_EQ(hibern8_sets.size(), 1u);
  EXPECT_EQ(hibern8_sets[0], kHibern8Time + 1);
}

TEST_F(InitTest, UniproTimingQuirksHostTActivateSetFailureFailsInit) {
  HostControllerProdManufIdReg::Get()
      .FromValue(0)
      .set_manufacturer_id(kGoogleManufacturerId)
      .WriteTo(mock_device_.GetRegisters());
  mock_device_.GetUicCmdProcessor().SetHook(
      UicCommandOpcode::kDmeSet,
      [](UfsMockDevice& mock_device, uint32_t ucmdarg1, uint32_t ucmdarg2, uint32_t ucmdarg3) {
        if (UicCommandArgument1Reg::Get().FromValue(ucmdarg1).mib_attribute() == PA_TActivate) {
          FailDmeCommand(mock_device);
          return;
        }
        UicCmdProcessor::DefaultDmeSetHandler(mock_device, ucmdarg1, ucmdarg2, ucmdarg3);
      });

  EXPECT_TRUE(StartDriverExpectingResult(mock_device_, driver_test()).is_error());
}

TEST_F(InitTest, UniproTimingQuirksHibern8TimeSetFailureFailsInit) {
  mock_device_.GetDeviceDesc().wManufacturerID = htobe16(kSamsungManufacturerId);
  mock_device_.GetUicCmdProcessor().SetHook(
      UicCommandOpcode::kDmeSet,
      [](UfsMockDevice& mock_device, uint32_t ucmdarg1, uint32_t ucmdarg2, uint32_t ucmdarg3) {
        if (UicCommandArgument1Reg::Get().FromValue(ucmdarg1).mib_attribute() == PA_Hibern8Time) {
          FailDmeCommand(mock_device);
          return;
        }
        UicCmdProcessor::DefaultDmeSetHandler(mock_device, ucmdarg1, ucmdarg2, ucmdarg3);
      });

  EXPECT_TRUE(StartDriverExpectingResult(mock_device_, driver_test()).is_error());
}

}  // namespace ufs
