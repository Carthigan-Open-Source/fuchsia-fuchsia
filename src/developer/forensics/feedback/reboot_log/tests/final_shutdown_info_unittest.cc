// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/feedback/reboot_log/final_shutdown_info.h"

#include <fidl/fuchsia.feedback/cpp/fidl.h>
#include <fidl/fuchsia.feedback/cpp/natural_ostream.h>

#include <cstdint>
#include <limits>
#include <optional>
#include <string>
#include <unordered_set>
#include <utility>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/developer/forensics/feedback/config.h"
#include "src/developer/forensics/feedback/reboot_log/hw_shutdown_reason.h"
#include "src/developer/forensics/testing/gpretty_printers.h"  // IWYU pragma: keep
#include "src/developer/forensics/utils/cobalt/metrics.h"

namespace forensics::feedback {
namespace {

using ::testing::TestParamInfo;
using ::testing::TestWithParam;
using ::testing::ValuesIn;

struct UngracefulTestParam {
  std::string test_name;
  FinalShutdownReason reason;
  SpontaneousRebootReason spontaneous_reboot_reason;
  std::optional<std::string> critical_process;
  cobalt::LastRebootReason expected_cobalt_reason;
  std::optional<fuchsia_feedback::RebootReason> expected_fidl_reboot_reason;
  std::string expected_crash_signature;
  std::string expected_crash_program_name;
  std::string expected_snapshot_annotation_reason;
};

class FinalShutdownInfoUngracefulTest : public TestWithParam<UngracefulTestParam> {};

INSTANTIATE_TEST_SUITE_P(
    WithVariousReasons, FinalShutdownInfoUngracefulTest,
    ValuesIn<UngracefulTestParam>({
        {
            .test_name = "NotParseable",
            .reason = FinalShutdownReason::kNotParseable,
            .spontaneous_reboot_reason = SpontaneousRebootReason::kSpontaneous,
            .critical_process = std::nullopt,
            .expected_cobalt_reason = cobalt::LastRebootReason::kUnknown,
            .expected_fidl_reboot_reason = std::nullopt,
            .expected_crash_signature = "fuchsia-reboot-log-not-parseable",
            .expected_crash_program_name = "reboot-log",
            .expected_snapshot_annotation_reason = "not parseable",
        },
        {
            .test_name = "Spontaneous",
            .reason = FinalShutdownReason::kSpontaneousReboot,
            .spontaneous_reboot_reason = SpontaneousRebootReason::kSpontaneous,
            .critical_process = std::nullopt,
            .expected_cobalt_reason = cobalt::LastRebootReason::kBriefPowerLoss,
            .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kBriefPowerLoss,
            .expected_crash_signature = "fuchsia-spontaneous-reboot",
            .expected_crash_program_name = "device",
            .expected_snapshot_annotation_reason = "spontaneous",
        },
        {
            .test_name = "BriefPowerLoss",
            .reason = FinalShutdownReason::kSpontaneousReboot,
            .spontaneous_reboot_reason = SpontaneousRebootReason::kBriefPowerLoss,
            .critical_process = std::nullopt,
            .expected_cobalt_reason = cobalt::LastRebootReason::kBriefPowerLoss,
            .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kBriefPowerLoss,
            .expected_crash_signature = "fuchsia-brief-power-loss",
            .expected_crash_program_name = "device",
            .expected_snapshot_annotation_reason = "brief loss of power",
        },
        {
            .test_name = "HardReset",
            .reason = FinalShutdownReason::kSpontaneousReboot,
            .spontaneous_reboot_reason = SpontaneousRebootReason::kHardReset,
            .critical_process = std::nullopt,
            .expected_cobalt_reason = cobalt::LastRebootReason::kBriefPowerLoss,
            .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kBriefPowerLoss,
            .expected_crash_signature = "fuchsia-hard-reset",
            .expected_crash_program_name = "device",
            .expected_snapshot_annotation_reason = "hard reset",
        },
        {
            .test_name = "KernelPanic",
            .reason = FinalShutdownReason::kKernelPanic,
            .spontaneous_reboot_reason = SpontaneousRebootReason::kSpontaneous,
            .critical_process = std::nullopt,
            .expected_cobalt_reason = cobalt::LastRebootReason::kKernelPanic,
            .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kKernelPanic,
            .expected_crash_signature = "fuchsia-kernel-panic",
            .expected_crash_program_name = "kernel",
            .expected_snapshot_annotation_reason = "kernel panic",
        },
        {
            .test_name = "OOM",
            .reason = FinalShutdownReason::kOom,
            .spontaneous_reboot_reason = SpontaneousRebootReason::kSpontaneous,
            .critical_process = std::nullopt,
            .expected_cobalt_reason = cobalt::LastRebootReason::kSystemOutOfMemory,
            .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kSystemOutOfMemory,
            .expected_crash_signature = "fuchsia-oom",
            .expected_crash_program_name = "system",
            .expected_snapshot_annotation_reason = "system out of memory",
        },
        {
            .test_name = "HardwareWatchdogTimeout",
            .reason = FinalShutdownReason::kHwWatchdog,
            .spontaneous_reboot_reason = SpontaneousRebootReason::kSpontaneous,
            .critical_process = std::nullopt,
            .expected_cobalt_reason = cobalt::LastRebootReason::kHardwareWatchdogTimeout,
            .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kHardwareWatchdogTimeout,
            .expected_crash_signature = "fuchsia-hw-watchdog-timeout",
            .expected_crash_program_name = "device",
            .expected_snapshot_annotation_reason = "hardware watchdog timeout",
        },
        {
            .test_name = "UserHardReset",
            .reason = FinalShutdownReason::kUserHardReset,
            .spontaneous_reboot_reason = SpontaneousRebootReason::kSpontaneous,
            .critical_process = std::nullopt,
            .expected_cobalt_reason = cobalt::LastRebootReason::kUserHardReset,
            .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kUserHardReset,
            .expected_crash_signature = "fuchsia-hard-reset-user-requested",
            .expected_crash_program_name = "device",
            .expected_snapshot_annotation_reason = "user request hard reset",
        },
        {
            .test_name = "SoftwareWatchdogTimeout",
            .reason = FinalShutdownReason::kSwWatchdog,
            .spontaneous_reboot_reason = SpontaneousRebootReason::kSpontaneous,
            .critical_process = std::nullopt,
            .expected_cobalt_reason = cobalt::LastRebootReason::kSoftwareWatchdogTimeout,
            .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kSoftwareWatchdogTimeout,
            .expected_crash_signature = "fuchsia-sw-watchdog-timeout",
            .expected_crash_program_name = "system",
            .expected_snapshot_annotation_reason = "software watchdog timeout",
        },
        {
            .test_name = "Brownout",
            .reason = FinalShutdownReason::kBrownout,
            .spontaneous_reboot_reason = SpontaneousRebootReason::kSpontaneous,
            .critical_process = std::nullopt,
            .expected_cobalt_reason = cobalt::LastRebootReason::kBrownout,
            .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kBrownout,
            .expected_crash_signature = "fuchsia-brownout",
            .expected_crash_program_name = "device",
            .expected_snapshot_annotation_reason = "brownout",
        },
        {
            .test_name = "RootJobTerminationNoCriticalProcess",
            .reason = FinalShutdownReason::kRootJobTermination,
            .spontaneous_reboot_reason = SpontaneousRebootReason::kSpontaneous,
            .critical_process = std::nullopt,
            .expected_cobalt_reason = cobalt::LastRebootReason::kRootJobTermination,
            .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kRootJobTermination,
            .expected_crash_signature = "fuchsia-root-job-termination",
            .expected_crash_program_name = "system",
            .expected_snapshot_annotation_reason = "root job termination",
        },
        {
            .test_name = "RootJobTerminationWithCriticalProcess",
            .reason = FinalShutdownReason::kRootJobTermination,
            .spontaneous_reboot_reason = SpontaneousRebootReason::kSpontaneous,
            .critical_process = "critical_process",
            .expected_cobalt_reason = cobalt::LastRebootReason::kRootJobTermination,
            .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kRootJobTermination,
            .expected_crash_signature = "fuchsia-reboot-critical_process-terminated",
            .expected_crash_program_name = "system",
            .expected_snapshot_annotation_reason = "root job termination",
        },
    }),
    [](const TestParamInfo<UngracefulTestParam>& info) { return info.param.test_name; });

TEST_P(FinalShutdownInfoUngracefulTest, CheckProperties) {
  const UngracefulTestParam& param = GetParam();
  const FinalShutdownInfo final_shutdown_info(param.reason, /*uptime=*/std::nullopt,
                                              /*runtime=*/std::nullopt, param.critical_process);

  EXPECT_TRUE(final_shutdown_info.IsCrash());
  EXPECT_EQ(final_shutdown_info.ToCobaltLastRebootReason(), param.expected_cobalt_reason);
  EXPECT_EQ(final_shutdown_info.ToCrashSignature(param.spontaneous_reboot_reason),
            param.expected_crash_signature);
  EXPECT_EQ(final_shutdown_info.ToCrashProgramName(), param.expected_crash_program_name);
  EXPECT_EQ(final_shutdown_info.ToFidlRebootReason(), param.expected_fidl_reboot_reason);
  EXPECT_EQ(final_shutdown_info.ToSnapshotAnnotationReason(param.spontaneous_reboot_reason),
            param.expected_snapshot_annotation_reason);
}

TEST(FinalShutdownInfoTest, Cold) {
  const FinalShutdownInfo final_shutdown_info(FinalShutdownReason::kCold,
                                              GracefulShutdownAction::kPoweroff);

  EXPECT_FALSE(final_shutdown_info.IsCrash());
  EXPECT_EQ(final_shutdown_info.ToCobaltLastRebootReason(), cobalt::LastRebootReason::kCold);
  EXPECT_EQ(final_shutdown_info.ToFidlRebootReason(), fuchsia_feedback::RebootReason::kCold);
  EXPECT_EQ(final_shutdown_info.ToGracefulShutdownAction(), GracefulShutdownAction::kPoweroff);
  EXPECT_EQ(final_shutdown_info.ToSnapshotAnnotationReason(SpontaneousRebootReason::kSpontaneous),
            "cold");
}

TEST(FinalShutdownInfoTest, SpontaneousDuringShutdown) {
  const FinalShutdownInfo final_shutdown_info(FinalShutdownReason::kSpontaneousRebootDuringShutdown,
                                              GracefulShutdownAction::kRebootToBootloader);

  EXPECT_TRUE(final_shutdown_info.IsCrash());
  EXPECT_EQ(final_shutdown_info.OptionallyGraceful(), std::make_optional(false));
  EXPECT_EQ(final_shutdown_info.OptionallyPlanned(), std::make_optional(false));
  EXPECT_EQ(final_shutdown_info.ToCobaltLastRebootReason(),
            cobalt::LastRebootReason::kSpontaneousRebootDuringShutdown);
  EXPECT_EQ(final_shutdown_info.ToCrashSignature(SpontaneousRebootReason::kSpontaneous),
            "fuchsia-spontaneous-reboot-during-shutdown");
  EXPECT_EQ(final_shutdown_info.ToCrashSignature(SpontaneousRebootReason::kBriefPowerLoss),
            "fuchsia-brief-power-loss-during-shutdown");
  EXPECT_EQ(final_shutdown_info.ToCrashSignature(SpontaneousRebootReason::kHardReset),
            "fuchsia-hard-reset-during-shutdown");
  EXPECT_EQ(final_shutdown_info.ToCrashProgramName(), "device");
  EXPECT_EQ(final_shutdown_info.ToFidlRebootReason(),
            fuchsia_feedback::RebootReason::kSpontaneousRebootDuringShutdown);
  EXPECT_EQ(final_shutdown_info.ToGracefulShutdownAction(),
            GracefulShutdownAction::kRebootToBootloader);
  EXPECT_EQ(final_shutdown_info.ToSnapshotAnnotationReason(SpontaneousRebootReason::kSpontaneous),
            "spontaneous during shutdown");
  EXPECT_EQ(
      final_shutdown_info.ToSnapshotAnnotationReason(SpontaneousRebootReason::kBriefPowerLoss),
      "brief loss of power during shutdown");
  EXPECT_EQ(final_shutdown_info.ToSnapshotAnnotationReason(SpontaneousRebootReason::kHardReset),
            "hard reset during shutdown");
  EXPECT_EQ(final_shutdown_info.ToSnapshotAnnotationGracefulAction(),
            ErrorOrString("reboot to bootloader"));
}

struct GracefulNoReportTestParams {
  std::string test_name;
  std::vector<GracefulShutdownReason> reasons;
  cobalt::LastRebootReason expected_cobalt_reason;
  fuchsia_feedback::RebootReason expected_fidl_reboot_reason;
  bool expected_planned;
  std::string expected_snapshot_annotation_reason;
};

class FinalShutdownInfoGracefulNoReportTest : public TestWithParam<GracefulNoReportTestParams> {};

std::vector<GracefulNoReportTestParams> GracefulNoReportTestCases() {
  return {
      {
          .test_name = "SystemUpdateAndNetstackMigration",
          .reasons = {
              GracefulShutdownReason::kSystemUpdate,
              GracefulShutdownReason::kNetstackMigration,
          },
          .expected_cobalt_reason = cobalt::LastRebootReason::kSystemUpdate,
          .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kSystemUpdate,
          .expected_planned = true,
          .expected_snapshot_annotation_reason = "system update",
      },
      {
          .test_name = "UserRequest",
          .reasons = {GracefulShutdownReason::kUserRequest},
          .expected_cobalt_reason = cobalt::LastRebootReason::kUserRequest,
          .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kUserRequest,
          .expected_planned = false,
          .expected_snapshot_annotation_reason = "user request",
      },
      {
          .test_name = "SystemUpdate",
          .reasons = {GracefulShutdownReason::kSystemUpdate},
          .expected_cobalt_reason = cobalt::LastRebootReason::kSystemUpdate,
          .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kSystemUpdate,
          .expected_planned = true,
          .expected_snapshot_annotation_reason = "system update",
      },
      {
          .test_name = "ZbiSwap",
          .reasons = {GracefulShutdownReason::kZbiSwap},
          .expected_cobalt_reason = cobalt::LastRebootReason::kZbiSwap,
          .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kZbiSwap,
          .expected_planned = false,
          .expected_snapshot_annotation_reason = "ZBI swap",
      },
      {
          .test_name = "GracefulFdr",
          .reasons = {GracefulShutdownReason::kFdr},
          .expected_cobalt_reason = cobalt::LastRebootReason::kFactoryDataReset,
          .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kFactoryDataReset,
          .expected_planned = false,
          .expected_snapshot_annotation_reason = "factory data reset",
      },
      {
          .test_name = "NetstackMigration",
          .reasons = {GracefulShutdownReason::kNetstackMigration},
          .expected_cobalt_reason = cobalt::LastRebootReason::kNetstackMigration,
          .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kNetstackMigration,
          .expected_planned = true,
          .expected_snapshot_annotation_reason = "netstack migration",
      },
      {
          .test_name = "AndroidNoReason",
          .reasons = {GracefulShutdownReason::kAndroidNoReason},
          .expected_cobalt_reason = cobalt::LastRebootReason::kAndroidNoReason,
          .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kAndroidNoReason,
          .expected_planned = false,
          .expected_snapshot_annotation_reason = "android no reason",
      },
      {
          .test_name = "DeveloperRequest",
          .reasons = {GracefulShutdownReason::kDeveloperRequest},
          .expected_cobalt_reason = cobalt::LastRebootReason::kDeveloperRequest,
          .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kDeveloperRequest,
          .expected_planned = false,
          .expected_snapshot_annotation_reason = "developer request",
      },
      {
          .test_name = "BatteryDrained",
          .reasons = {GracefulShutdownReason::kBatteryDrained},
          .expected_cobalt_reason = cobalt::LastRebootReason::kBatteryDrained,
          .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kBatteryDrained,
          .expected_planned = false,
          .expected_snapshot_annotation_reason = "battery drained",
      },
  };
}

INSTANTIATE_TEST_SUITE_P(WithVariousReasons, FinalShutdownInfoGracefulNoReportTest,
                         ValuesIn(GracefulNoReportTestCases()),
                         [](const TestParamInfo<GracefulNoReportTestParams>& info) {
                           return info.param.test_name;
                         });

TEST_P(FinalShutdownInfoGracefulNoReportTest, CheckProperties) {
  const GracefulNoReportTestParams& params = GetParam();
  const FinalShutdownInfo final_shutdown_info = FinalShutdownInfo::MakeFinalShutdownInfo(
      HwShutdownReason::kWarm, ZirconShutdownReason::kNoCrash,
      GracefulShutdownInfo{GracefulShutdownAction::kNotParseable, params.reasons},
      /*not_a_fdr=*/true, /*supports_user_initiated_poweroffs=*/false,
      /*uptime=*/std::nullopt, /*runtime=*/std::nullopt, /*critical_process=*/std::nullopt);

  EXPECT_FALSE(final_shutdown_info.IsCrash());
  EXPECT_EQ(final_shutdown_info.OptionallyGraceful(), true);
  EXPECT_EQ(final_shutdown_info.OptionallyPlanned(), params.expected_planned);
  EXPECT_EQ(final_shutdown_info.ToCobaltLastRebootReason(), params.expected_cobalt_reason);
  EXPECT_EQ(final_shutdown_info.ToFidlRebootReason(), params.expected_fidl_reboot_reason);
  EXPECT_EQ(final_shutdown_info.ToSnapshotAnnotationReason(SpontaneousRebootReason::kSpontaneous),
            params.expected_snapshot_annotation_reason);
}

struct GracefulTestParams {
  std::string test_name;
  std::vector<GracefulShutdownReason> reasons;
  cobalt::LastRebootReason expected_cobalt_reason;
  std::optional<fuchsia_feedback::RebootReason> expected_fidl_reboot_reason;
  std::string expected_crash_signature;
  std::string expected_crash_program_name;
  bool expected_graceful;
  std::string expected_snapshot_annotation_reason;
};

class FinalShutdownInfoGracefulTest : public TestWithParam<GracefulTestParams> {};

std::vector<GracefulTestParams> GracefulTestCases() {
  return {
      {
          .test_name = "GenericGraceful",
          .reasons = {},
          .expected_cobalt_reason = cobalt::LastRebootReason::kGenericGraceful,
          .expected_fidl_reboot_reason = std::nullopt,
          .expected_crash_signature = "fuchsia-shutdown-undetermined-userspace-reason",
          .expected_crash_program_name = "system",
          .expected_graceful = true,
          .expected_snapshot_annotation_reason = "graceful",
      },
      {
          .test_name = "NotSupported",
          .reasons = {GracefulShutdownReason::kNotSupported},
          .expected_cobalt_reason = cobalt::LastRebootReason::kGenericGraceful,
          .expected_fidl_reboot_reason = std::nullopt,
          .expected_crash_signature = "fuchsia-shutdown-undetermined-userspace-reason",
          .expected_crash_program_name = "system",
          .expected_graceful = true,
          .expected_snapshot_annotation_reason = "graceful",
      },
      {
          .test_name = "NotParseable",
          .reasons = {GracefulShutdownReason::kNotParseable},
          .expected_cobalt_reason = cobalt::LastRebootReason::kGenericGraceful,
          .expected_fidl_reboot_reason = std::nullopt,
          .expected_crash_signature = "fuchsia-shutdown-undetermined-userspace-reason",
          .expected_crash_program_name = "system",
          .expected_graceful = true,
          .expected_snapshot_annotation_reason = "graceful",
      },
      {
          .test_name = "UnexpectedMultipleGraceful",
          .reasons = {
              GracefulShutdownReason::kAndroidCriticalProcessFailure,
              GracefulShutdownReason::kSessionFailure,
          },
          .expected_cobalt_reason = cobalt::LastRebootReason::kUnexpectedReasonGraceful,
          .expected_fidl_reboot_reason = std::nullopt,
          .expected_crash_signature = "fuchsia-shutdown-unexpected-userspace-reason",
          .expected_crash_program_name = "system",
          .expected_graceful = true,
          .expected_snapshot_annotation_reason = "graceful",
      },
      {
          .test_name = "HighTemperature",
          .reasons = {GracefulShutdownReason::kHighTemperature},
          .expected_cobalt_reason = cobalt::LastRebootReason::kHighTemperature,
          .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kHighTemperature,
          .expected_crash_signature = "fuchsia-shutdown-high-temperature",
          .expected_crash_program_name = "system",
          .expected_graceful = true,
          .expected_snapshot_annotation_reason = "device too hot",
      },
      {
          .test_name = "SessionFailure",
          .reasons = {GracefulShutdownReason::kSessionFailure},
          .expected_cobalt_reason = cobalt::LastRebootReason::kSessionFailure,
          .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kSessionFailure,
          .expected_crash_signature = "fuchsia-session-failure",
          .expected_crash_program_name = "system",
          .expected_graceful = true,
          .expected_snapshot_annotation_reason = "fatal session failure",
      },
      {
          .test_name = "SysmgrFailure",
          .reasons = {GracefulShutdownReason::kSysmgrFailure},
          .expected_cobalt_reason = cobalt::LastRebootReason::kSysmgrFailure,
          .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kSysmgrFailure,
          .expected_crash_signature = "fuchsia-sysmgr-failure",
          .expected_crash_program_name = "system",
          .expected_graceful = true,
          .expected_snapshot_annotation_reason = "fatal sysmgr failure",
      },
      {
          .test_name = "CriticalComponentFailure",
          .reasons = {GracefulShutdownReason::kCriticalComponentFailure},
          .expected_cobalt_reason = cobalt::LastRebootReason::kCriticalComponentFailure,
          .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kCriticalComponentFailure,
          .expected_crash_signature = "fuchsia-critical-component-failure",
          .expected_crash_program_name = "system",
          .expected_graceful = true,
          .expected_snapshot_annotation_reason = "fatal critical component failure",
      },
      {
          .test_name = "CriticalDriverFailure",
          .reasons = {GracefulShutdownReason::kCriticalDriverFailure},
          .expected_cobalt_reason = cobalt::LastRebootReason::kCriticalDriverFailure,
          .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kCriticalDriverFailure,
          .expected_crash_signature = "fuchsia-critical-driver-failure",
          .expected_crash_program_name = "system",
          .expected_graceful = true,
          .expected_snapshot_annotation_reason = "fatal critical driver failure",
      },
      {
          .test_name = "RetrySystemUpdate",
          .reasons = {GracefulShutdownReason::kRetrySystemUpdate},
          .expected_cobalt_reason = cobalt::LastRebootReason::kRetrySystemUpdate,
          .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kRetrySystemUpdate,
          .expected_crash_signature = "fuchsia-retry-system-update",
          .expected_crash_program_name = "system",
          .expected_graceful = true,
          .expected_snapshot_annotation_reason = "retry system update",
      },
      {
          .test_name = "OOM",
          .reasons = {GracefulShutdownReason::kOutOfMemory},
          .expected_cobalt_reason = cobalt::LastRebootReason::kSystemOutOfMemory,
          .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kSystemOutOfMemory,
          .expected_crash_signature = "fuchsia-oom",
          .expected_crash_program_name = "system",
          .expected_graceful = false,
          .expected_snapshot_annotation_reason = "system out of memory",
      },
      {
          .test_name = "AndroidUnexpectedReason",
          .reasons = {GracefulShutdownReason::kAndroidUnexpectedReason},
          .expected_cobalt_reason = cobalt::LastRebootReason::kAndroidUnexpectedReason,
          .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kAndroidUnexpectedReason,
          .expected_crash_signature = "fuchsia-shutdown-android-unexpected-reason",
          .expected_crash_program_name = "android",
          .expected_graceful = true,
          .expected_snapshot_annotation_reason = "android unexpected reason",
      },
      {
          .test_name = "AndroidRescueParty",
          .reasons = {GracefulShutdownReason::kAndroidRescueParty},
          .expected_cobalt_reason = cobalt::LastRebootReason::kAndroidRescueParty,
          .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kAndroidRescueParty,
          .expected_crash_signature = "fuchsia-shutdown-android-rescue-party",
          .expected_crash_program_name = "android",
          .expected_graceful = true,
          .expected_snapshot_annotation_reason = "android rescue party",
      },
      {
          .test_name = "AndroidCriticalProcessFailure",
          .reasons = {GracefulShutdownReason::kAndroidCriticalProcessFailure},
          .expected_cobalt_reason = cobalt::LastRebootReason::kAndroidCriticalProcessFailure,
          .expected_fidl_reboot_reason =
              fuchsia_feedback::RebootReason::kAndroidCriticalProcessFailure,
          .expected_crash_signature = "fuchsia-shutdown-android-critical-process-failure",
          .expected_crash_program_name = "android",
          .expected_graceful = true,
          .expected_snapshot_annotation_reason = "android critical process failure",
      },
      {
          .test_name = "UserRequestDeviceStuck",
          .reasons = {GracefulShutdownReason::kUserRequestDeviceStuck},
          .expected_cobalt_reason = cobalt::LastRebootReason::kUserRequestDeviceStuck,
          .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kUserRequestDeviceStuck,
          .expected_crash_signature = "fuchsia-shutdown-user-request-device-stuck",
          .expected_crash_program_name = "system",
          .expected_graceful = true,
          .expected_snapshot_annotation_reason = "user request device stuck",
      },
      {
          .test_name = "SuspensionFailure",
          .reasons = {GracefulShutdownReason::kSuspensionFailure},
          .expected_cobalt_reason = cobalt::LastRebootReason::kSuspensionFailure,
          .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kSuspensionFailure,
          .expected_crash_signature = "fuchsia-shutdown-suspension-failure",
          .expected_crash_program_name = "system",
          .expected_graceful = true,
          .expected_snapshot_annotation_reason = "suspension failure",
      },
      {
          .test_name = "PowerLevelTransitionStuck",
          .reasons = {GracefulShutdownReason::kPowerLevelTransitionStuck},
          .expected_cobalt_reason = cobalt::LastRebootReason::kPowerLevelTransitionStuck,
          .expected_fidl_reboot_reason = fuchsia_feedback::RebootReason::kPowerLevelTransitionStuck,
          .expected_crash_signature = "fuchsia-shutdown-power-level-transition-stuck",
          .expected_crash_program_name = "system",
          .expected_graceful = true,
          .expected_snapshot_annotation_reason = "power level transition stuck",
      },
  };
}

INSTANTIATE_TEST_SUITE_P(WithVariousReasons, FinalShutdownInfoGracefulTest,
                         ValuesIn(GracefulTestCases()),
                         [](const TestParamInfo<GracefulTestParams>& info) {
                           return info.param.test_name;
                         });

TEST_P(FinalShutdownInfoGracefulTest, CheckProperties) {
  const GracefulTestParams& params = GetParam();
  const FinalShutdownInfo final_shutdown_info = FinalShutdownInfo::MakeFinalShutdownInfo(
      HwShutdownReason::kWarm, ZirconShutdownReason::kNoCrash,
      GracefulShutdownInfo{GracefulShutdownAction::kReboot, params.reasons},
      /*not_a_fdr=*/true, /*supports_user_initiated_poweroffs=*/false,
      /*uptime=*/std::nullopt, /*runtime=*/std::nullopt, /*critical_process=*/std::nullopt);

  EXPECT_TRUE(final_shutdown_info.IsCrash());
  EXPECT_EQ(final_shutdown_info.OptionallyGraceful(), params.expected_graceful);
  EXPECT_EQ(final_shutdown_info.OptionallyPlanned(), false);
  EXPECT_EQ(final_shutdown_info.ToCobaltLastRebootReason(), params.expected_cobalt_reason);
  EXPECT_EQ(final_shutdown_info.ToFidlRebootReason(), params.expected_fidl_reboot_reason);
  EXPECT_EQ(final_shutdown_info.ToCrashSignature(SpontaneousRebootReason::kSpontaneous),
            params.expected_crash_signature);
  EXPECT_EQ(final_shutdown_info.ToCrashProgramName(), params.expected_crash_program_name);
  EXPECT_EQ(final_shutdown_info.ToSnapshotAnnotationReason(SpontaneousRebootReason::kSpontaneous),
            params.expected_snapshot_annotation_reason);
}

TEST(FinalShutdownInfoTest, InferredFdr) {
  const FinalShutdownInfo final_shutdown_info = FinalShutdownInfo::MakeFinalShutdownInfo(
      HwShutdownReason::kWarm, ZirconShutdownReason::kNoCrash,
      /*graceful_shutdown_info=*/std::nullopt,
      /*not_a_fdr=*/false, /*supports_user_initiated_poweroffs=*/false,
      /*uptime=*/std::nullopt, /*runtime=*/std::nullopt, /*critical_process=*/std::nullopt);

  EXPECT_FALSE(final_shutdown_info.IsCrash());
  EXPECT_EQ(final_shutdown_info.ToCobaltLastRebootReason(),
            cobalt::LastRebootReason::kFactoryDataReset);
  EXPECT_EQ(final_shutdown_info.ToFidlRebootReason(),
            fuchsia_feedback::RebootReason::kFactoryDataReset);
}

TEST(FinalShutdownInfoTest, InferredFdr_Cold) {
  const FinalShutdownInfo final_shutdown_info = FinalShutdownInfo::MakeFinalShutdownInfo(
      HwShutdownReason::kCold, ZirconShutdownReason::kNotSet,
      /*graceful_shutdown_info=*/std::nullopt,
      /*not_a_fdr=*/false, /*supports_user_initiated_poweroffs=*/false,
      /*uptime=*/std::nullopt, /*runtime=*/std::nullopt, /*critical_process=*/std::nullopt);

  EXPECT_FALSE(final_shutdown_info.IsCrash());
  EXPECT_EQ(final_shutdown_info.ToCobaltLastRebootReason(),
            cobalt::LastRebootReason::kFactoryDataReset);
  EXPECT_EQ(final_shutdown_info.ToFidlRebootReason(),
            fuchsia_feedback::RebootReason::kFactoryDataReset);
}

TEST(FinalShutdownInfoTest, GracefulOnCold) {
  const FinalShutdownInfo final_shutdown_info = FinalShutdownInfo::MakeFinalShutdownInfo(
      HwShutdownReason::kCold, ZirconShutdownReason::kNotSet,
      GracefulShutdownInfo{
          .action = GracefulShutdownAction::kReboot,
          .reasons = {GracefulShutdownReason::kUserRequest},
      },
      /*not_a_fdr=*/true, /*supports_user_initiated_poweroffs=*/false,
      /*uptime=*/std::nullopt, /*runtime=*/std::nullopt, /*critical_process=*/std::nullopt);

  EXPECT_EQ(final_shutdown_info.ToGracefulShutdownAction(), GracefulShutdownAction::kReboot);
  EXPECT_EQ(final_shutdown_info.ToRebootReasonString(), "USER REQUEST");
}

TEST(FinalShutdownInfoTest, GracefulPoweroffOnCold) {
  const FinalShutdownInfo final_shutdown_info = FinalShutdownInfo::MakeFinalShutdownInfo(
      HwShutdownReason::kCold, ZirconShutdownReason::kNotSet,
      GracefulShutdownInfo{
          .action = GracefulShutdownAction::kPoweroff,
          .reasons = {GracefulShutdownReason::kUserRequest},
      },
      /*not_a_fdr=*/true, /*supports_user_initiated_poweroffs=*/false,
      /*uptime=*/std::nullopt, /*runtime=*/std::nullopt, /*critical_process=*/std::nullopt);

  EXPECT_EQ(final_shutdown_info.ToGracefulShutdownAction(), GracefulShutdownAction::kPoweroff);
  EXPECT_EQ(final_shutdown_info.ToRebootReasonString(), "USER REQUEST");
}

TEST(FinalShutdownInfoTest, EmptyGracefulReasonsOnCold) {
  const FinalShutdownInfo final_shutdown_info = FinalShutdownInfo::MakeFinalShutdownInfo(
      HwShutdownReason::kCold, ZirconShutdownReason::kNotSet,
      GracefulShutdownInfo{
          .action = GracefulShutdownAction::kReboot,
          .reasons = {},
      },
      /*not_a_fdr=*/true, /*supports_user_initiated_poweroffs=*/false,
      /*uptime=*/std::nullopt, /*runtime=*/std::nullopt, /*critical_process=*/std::nullopt);

  EXPECT_EQ(final_shutdown_info.ToGracefulShutdownAction(), GracefulShutdownAction::kReboot);
  EXPECT_EQ(final_shutdown_info.ToRebootReasonString(), "GENERIC GRACEFUL");
}

TEST(FinalShutdownInfoTest, NoGracefulInfoOnCold) {
  const FinalShutdownInfo final_shutdown_info = FinalShutdownInfo::MakeFinalShutdownInfo(
      HwShutdownReason::kCold, ZirconShutdownReason::kNotSet,
      /*graceful_shutdown_info=*/std::nullopt,
      /*not_a_fdr=*/true, /*supports_user_initiated_poweroffs=*/false,
      /*uptime=*/std::nullopt, /*runtime=*/std::nullopt, /*critical_process=*/std::nullopt);

  EXPECT_FALSE(final_shutdown_info.ToGracefulShutdownAction().has_value());
  EXPECT_EQ(final_shutdown_info.ToRebootReasonString(), "COLD");
}

TEST(FinalShutdownInfoTest, ZirconUnknownWithoutContextIsSpontaneous) {
  const FinalShutdownInfo final_shutdown_info = FinalShutdownInfo::MakeFinalShutdownInfo(
      HwShutdownReason::kUndefined, ZirconShutdownReason::kUnknown,
      /*graceful_shutdown_info=*/std::nullopt,
      /*not_a_fdr=*/true, /*supports_user_initiated_poweroffs=*/true,
      /*uptime=*/zx::msec(5000), /*runtime=*/zx::msec(4000), /*critical_process=*/std::nullopt);

  EXPECT_EQ(final_shutdown_info.ToRebootReasonString(), "SPONTANEOUS");
  EXPECT_EQ(final_shutdown_info.ToGracefulShutdownAction(), std::nullopt);
  EXPECT_EQ(final_shutdown_info.Uptime(), zx::msec(5000));
  EXPECT_EQ(final_shutdown_info.Runtime(), zx::msec(4000));
}

TEST(FinalShutdownInfoTest, ZirconUnknownWithGracefulShutdownInfoIsDuringShutdown) {
  for (const GracefulShutdownAction action : {
           GracefulShutdownAction::kPoweroff,
           GracefulShutdownAction::kReboot,
           GracefulShutdownAction::kRebootToRecovery,
           GracefulShutdownAction::kRebootToBootloader,
           GracefulShutdownAction::kNotSupported,
           GracefulShutdownAction::kNotParseable,
       }) {
    SCOPED_TRACE(ToString(action));
    const FinalShutdownInfo final_shutdown_info = FinalShutdownInfo::MakeFinalShutdownInfo(
        HwShutdownReason::kUndefined, ZirconShutdownReason::kUnknown,
        GracefulShutdownInfo{action, {GracefulShutdownReason::kSystemUpdate}},
        /*not_a_fdr=*/true, /*supports_user_initiated_poweroffs=*/true,
        /*uptime=*/zx::msec(5000), /*runtime=*/zx::msec(4000), /*critical_process=*/std::nullopt);

    EXPECT_TRUE(final_shutdown_info.IsCrash());
    EXPECT_EQ(final_shutdown_info.ToRebootReasonString(), "SPONTANEOUS DURING SHUTDOWN");
    EXPECT_EQ(final_shutdown_info.ToGracefulShutdownAction(), action);
    EXPECT_EQ(final_shutdown_info.Uptime(), zx::msec(5000));
    EXPECT_EQ(final_shutdown_info.Runtime(), zx::msec(4000));
  }
}

TEST(FinalShutdownInfoTest, ZirconUnknownAfterFdrIsDuringShutdown) {
  const FinalShutdownInfo final_shutdown_info = FinalShutdownInfo::MakeFinalShutdownInfo(
      HwShutdownReason::kUndefined, ZirconShutdownReason::kUnknown,
      /*graceful_shutdown_info=*/std::nullopt,
      /*not_a_fdr=*/false, /*supports_user_initiated_poweroffs=*/true,
      /*uptime=*/zx::msec(5000), /*runtime=*/zx::msec(4000), /*critical_process=*/std::nullopt);

  EXPECT_TRUE(final_shutdown_info.IsCrash());
  EXPECT_EQ(final_shutdown_info.ToRebootReasonString(), "SPONTANEOUS DURING SHUTDOWN");
  EXPECT_EQ(final_shutdown_info.ToGracefulShutdownAction(), std::nullopt);
  EXPECT_EQ(final_shutdown_info.Uptime(), zx::msec(5000));
  EXPECT_EQ(final_shutdown_info.Runtime(), zx::msec(4000));
}

TEST(FinalShutdownInfoTest, ZirconUnknownAfterFdrKeepsGracefulShutdownAction) {
  const FinalShutdownInfo final_shutdown_info = FinalShutdownInfo::MakeFinalShutdownInfo(
      HwShutdownReason::kUndefined, ZirconShutdownReason::kUnknown,
      GracefulShutdownInfo{GracefulShutdownAction::kReboot, {GracefulShutdownReason::kFdr}},
      /*not_a_fdr=*/false, /*supports_user_initiated_poweroffs=*/true,
      /*uptime=*/std::nullopt, /*runtime=*/std::nullopt, /*critical_process=*/std::nullopt);

  EXPECT_EQ(final_shutdown_info.ToRebootReasonString(), "SPONTANEOUS DURING SHUTDOWN");
  EXPECT_EQ(final_shutdown_info.ToGracefulShutdownAction(), GracefulShutdownAction::kReboot);
}

TEST(FinalShutdownInfoTest, HwRebootReasonTrumpsZirconUnknownDuringShutdown) {
  const GracefulShutdownInfo graceful_shutdown_info{GracefulShutdownAction::kReboot,
                                                    {GracefulShutdownReason::kSystemUpdate}};

  EXPECT_EQ(FinalShutdownInfo::MakeFinalShutdownInfo(
                HwShutdownReason::kUserHardReset, ZirconShutdownReason::kUnknown,
                graceful_shutdown_info, /*not_a_fdr=*/true,
                /*supports_user_initiated_poweroffs=*/true, /*uptime=*/std::nullopt,
                /*runtime=*/std::nullopt, /*critical_process=*/std::nullopt)
                .ToRebootReasonString(),
            "USER HARD RESET");
  EXPECT_EQ(FinalShutdownInfo::MakeFinalShutdownInfo(
                HwShutdownReason::kWatchdog, ZirconShutdownReason::kUnknown, graceful_shutdown_info,
                /*not_a_fdr=*/true,
                /*supports_user_initiated_poweroffs=*/true, /*uptime=*/std::nullopt,
                /*runtime=*/std::nullopt, /*critical_process=*/std::nullopt)
                .ToRebootReasonString(),
            "HARDWARE WATCHDOG TIMEOUT");
}

TEST(FinalShutdownInfoTest, ZirconCrashReasonTrumpsGracefulShutdownInfoAndFdr) {
  const FinalShutdownInfo final_shutdown_info = FinalShutdownInfo::MakeFinalShutdownInfo(
      HwShutdownReason::kUndefined, ZirconShutdownReason::kKernelPanic,
      GracefulShutdownInfo{GracefulShutdownAction::kReboot,
                           {GracefulShutdownReason::kSystemUpdate}},
      /*not_a_fdr=*/false, /*supports_user_initiated_poweroffs=*/true,
      /*uptime=*/std::nullopt, /*runtime=*/std::nullopt, /*critical_process=*/std::nullopt);

  EXPECT_EQ(final_shutdown_info.ToRebootReasonString(), "KERNEL PANIC");
}

// Verifies a brownout after graceful poweroff without a Zircon crashlog uses the graceful reason.
TEST(FinalShutdownInfoTest, BrownoutAfterGracefulPoweroffWithNoZirconReason) {
  const GracefulShutdownInfo graceful_info = {
      .action = GracefulShutdownAction::kPoweroff,
      .reasons = {GracefulShutdownReason::kBatteryDrained},
  };
  const FinalShutdownInfo final_shutdown_info = FinalShutdownInfo::MakeFinalShutdownInfo(
      HwShutdownReason::kBrownout, ZirconShutdownReason::kNotSet, graceful_info,
      /*not_a_fdr=*/true, /*supports_user_initiated_poweroffs=*/true,
      /*uptime=*/zx::msec(5000), /*runtime=*/zx::msec(4000), /*critical_process=*/std::nullopt);

  EXPECT_FALSE(final_shutdown_info.IsCrash());
  EXPECT_EQ(final_shutdown_info.OptionallyGraceful(), true);
  EXPECT_EQ(final_shutdown_info.ToGracefulShutdownAction(), GracefulShutdownAction::kPoweroff);
  EXPECT_EQ(final_shutdown_info.ToRebootReasonString(), "BATTERY DRAINED");
  EXPECT_EQ(final_shutdown_info.ToCobaltLastRebootReason(),
            cobalt::LastRebootReason::kBatteryDrained);
  EXPECT_EQ(final_shutdown_info.ToFidlRebootReason(),
            fuchsia_feedback::RebootReason::kBatteryDrained);
  EXPECT_EQ(final_shutdown_info.Uptime(), zx::msec(5000));
  EXPECT_EQ(final_shutdown_info.Runtime(), zx::msec(4000));
}

// Verifies a brownout after graceful poweroff with Zircon NO CRASH uses the graceful reason.
TEST(FinalShutdownInfoTest, BrownoutAfterGracefulPoweroffWithNoCrash) {
  const GracefulShutdownInfo graceful_info = {
      .action = GracefulShutdownAction::kPoweroff,
      .reasons = {GracefulShutdownReason::kUserRequest},
  };
  const FinalShutdownInfo final_shutdown_info = FinalShutdownInfo::MakeFinalShutdownInfo(
      HwShutdownReason::kBrownout, ZirconShutdownReason::kNoCrash, graceful_info,
      /*not_a_fdr=*/true, /*supports_user_initiated_poweroffs=*/true, /*uptime=*/std::nullopt,
      /*runtime=*/std::nullopt, /*critical_process=*/std::nullopt);

  EXPECT_FALSE(final_shutdown_info.IsCrash());
  EXPECT_EQ(final_shutdown_info.ToGracefulShutdownAction(), GracefulShutdownAction::kPoweroff);
  EXPECT_EQ(final_shutdown_info.ToRebootReasonString(), "USER REQUEST");
  EXPECT_EQ(final_shutdown_info.ToCobaltLastRebootReason(), cobalt::LastRebootReason::kUserRequest);
  EXPECT_EQ(final_shutdown_info.ToFidlRebootReason(), fuchsia_feedback::RebootReason::kUserRequest);
}

// Verifies a brownout after graceful poweroff with inferred FDR resolves to factory data reset.
TEST(FinalShutdownInfoTest, BrownoutAfterGracefulPoweroffWithFdr) {
  const GracefulShutdownInfo graceful_info = {
      .action = GracefulShutdownAction::kPoweroff,
      .reasons = {GracefulShutdownReason::kUserRequest},
  };
  const FinalShutdownInfo final_shutdown_info = FinalShutdownInfo::MakeFinalShutdownInfo(
      HwShutdownReason::kBrownout, ZirconShutdownReason::kNotSet, graceful_info,
      /*not_a_fdr=*/false, /*supports_user_initiated_poweroffs=*/true, /*uptime=*/std::nullopt,
      /*runtime=*/std::nullopt, /*critical_process=*/std::nullopt);

  EXPECT_FALSE(final_shutdown_info.IsCrash());
  EXPECT_EQ(final_shutdown_info.ToGracefulShutdownAction(), std::nullopt);
  EXPECT_EQ(final_shutdown_info.ToCobaltLastRebootReason(),
            cobalt::LastRebootReason::kFactoryDataReset);
  EXPECT_EQ(final_shutdown_info.ToFidlRebootReason(),
            fuchsia_feedback::RebootReason::kFactoryDataReset);
}

// Verifies a brownout during graceful poweroff with Zircon UNKNOWN still resolves to brownout.
TEST(FinalShutdownInfoTest, BrownoutDuringGracefulPoweroffWithZirconUnknown) {
  const GracefulShutdownInfo graceful_info = {
      .action = GracefulShutdownAction::kPoweroff,
      .reasons = {GracefulShutdownReason::kBatteryDrained},
  };
  const FinalShutdownInfo final_shutdown_info = FinalShutdownInfo::MakeFinalShutdownInfo(
      HwShutdownReason::kBrownout, ZirconShutdownReason::kUnknown, graceful_info,
      /*not_a_fdr=*/true, /*supports_user_initiated_poweroffs=*/true, /*uptime=*/std::nullopt,
      /*runtime=*/std::nullopt, /*critical_process=*/std::nullopt);

  EXPECT_TRUE(final_shutdown_info.IsCrash());
  EXPECT_EQ(final_shutdown_info.ToGracefulShutdownAction(), std::nullopt);
  EXPECT_EQ(final_shutdown_info.ToRebootReasonString(), "BROWNOUT");
  EXPECT_EQ(final_shutdown_info.ToCobaltLastRebootReason(), cobalt::LastRebootReason::kBrownout);
  EXPECT_EQ(final_shutdown_info.ToFidlRebootReason(), fuchsia_feedback::RebootReason::kBrownout);
}

// Verifies a brownout with graceful poweroff and a Zircon crash or bad log stays brownout.
TEST(FinalShutdownInfoTest, BrownoutWithGracefulPoweroffAndZirconCrash) {
  const GracefulShutdownInfo graceful_info = {
      .action = GracefulShutdownAction::kPoweroff,
      .reasons = {GracefulShutdownReason::kUserRequest},
  };
  for (const ZirconShutdownReason zircon_reason : {
           ZirconShutdownReason::kKernelPanic,
           ZirconShutdownReason::kOOM,
           ZirconShutdownReason::kSwWatchdog,
           ZirconShutdownReason::kRootJobTermination,
           ZirconShutdownReason::kNotParseable,
       }) {
    SCOPED_TRACE(int{std::to_underlying(zircon_reason)});
    const FinalShutdownInfo final_shutdown_info = FinalShutdownInfo::MakeFinalShutdownInfo(
        HwShutdownReason::kBrownout, zircon_reason, graceful_info, /*not_a_fdr=*/true,
        /*supports_user_initiated_poweroffs=*/true, /*uptime=*/std::nullopt,
        /*runtime=*/std::nullopt, /*critical_process=*/std::nullopt);

    EXPECT_TRUE(final_shutdown_info.IsCrash());
    EXPECT_EQ(final_shutdown_info.ToGracefulShutdownAction(), std::nullopt);
    EXPECT_EQ(final_shutdown_info.ToRebootReasonString(), "BROWNOUT");
    EXPECT_EQ(final_shutdown_info.ToCobaltLastRebootReason(), cobalt::LastRebootReason::kBrownout);
    EXPECT_EQ(final_shutdown_info.ToFidlRebootReason(), fuchsia_feedback::RebootReason::kBrownout);
  }
}

// Verifies a brownout with non-poweroff graceful actions still resolves to a brownout crash.
TEST(FinalShutdownInfoTest, BrownoutWithNonPoweroffGracefulActions) {
  for (const GracefulShutdownAction action : {
           GracefulShutdownAction::kReboot,
           GracefulShutdownAction::kRebootToRecovery,
           GracefulShutdownAction::kRebootToBootloader,
           GracefulShutdownAction::kNotSupported,
           GracefulShutdownAction::kNotParseable,
       }) {
    for (const ZirconShutdownReason zircon_reason : {
             ZirconShutdownReason::kNoCrash,
             ZirconShutdownReason::kNotSet,
         }) {
      SCOPED_TRACE(ToString(action));
      SCOPED_TRACE(int{std::to_underlying(zircon_reason)});
      const GracefulShutdownInfo graceful_info = {
          .action = action,
          .reasons = {GracefulShutdownReason::kUserRequest},
      };
      const FinalShutdownInfo final_shutdown_info = FinalShutdownInfo::MakeFinalShutdownInfo(
          HwShutdownReason::kBrownout, zircon_reason, graceful_info, /*not_a_fdr=*/true,
          /*supports_user_initiated_poweroffs=*/true, /*uptime=*/std::nullopt,
          /*runtime=*/std::nullopt, /*critical_process=*/std::nullopt);

      EXPECT_TRUE(final_shutdown_info.IsCrash());
      EXPECT_EQ(final_shutdown_info.ToGracefulShutdownAction(), std::nullopt);
      EXPECT_EQ(final_shutdown_info.ToRebootReasonString(), "BROWNOUT");
      EXPECT_EQ(final_shutdown_info.ToCobaltLastRebootReason(),
                cobalt::LastRebootReason::kBrownout);
      EXPECT_EQ(final_shutdown_info.ToFidlRebootReason(),
                fuchsia_feedback::RebootReason::kBrownout);
    }
  }
}

// Verifies a brownout without graceful shutdown info still resolves to a brownout crash.
TEST(FinalShutdownInfoTest, BrownoutWithoutGracefulShutdownInfo) {
  const FinalShutdownInfo final_shutdown_info = FinalShutdownInfo::MakeFinalShutdownInfo(
      HwShutdownReason::kBrownout, ZirconShutdownReason::kNotSet,
      /*graceful_shutdown_info=*/std::nullopt, /*not_a_fdr=*/true,
      /*supports_user_initiated_poweroffs=*/true, /*uptime=*/std::nullopt, /*runtime=*/std::nullopt,
      /*critical_process=*/std::nullopt);

  EXPECT_TRUE(final_shutdown_info.IsCrash());
  EXPECT_EQ(final_shutdown_info.ToGracefulShutdownAction(), std::nullopt);
  EXPECT_EQ(final_shutdown_info.ToRebootReasonString(), "BROWNOUT");
  EXPECT_EQ(final_shutdown_info.ToCobaltLastRebootReason(), cobalt::LastRebootReason::kBrownout);
  EXPECT_EQ(final_shutdown_info.ToFidlRebootReason(), fuchsia_feedback::RebootReason::kBrownout);
}

TEST(FinalShutdownInfoTest, JsonSerializationWithCriticalProcess) {
  FinalShutdownInfo info(FinalShutdownReason::kRootJobTermination, zx::msec(1000), zx::msec(500),
                         "test-critical-process");
  const std::string json = info.ToJson();

  const std::optional<FinalShutdownInfo> parsed_info = FinalShutdownInfo::FromJson(json);
  ASSERT_TRUE(parsed_info.has_value());

  EXPECT_EQ(parsed_info->ToRebootReasonString(), info.ToRebootReasonString());
  EXPECT_EQ(parsed_info->Uptime(), info.Uptime());
  EXPECT_EQ(parsed_info->Runtime(), info.Runtime());
  EXPECT_EQ(parsed_info->ToCrashSignature(SpontaneousRebootReason::kSpontaneous),
            info.ToCrashSignature(SpontaneousRebootReason::kSpontaneous));
}

TEST(FinalShutdownInfoTest, JsonSerializationWithAction) {
  FinalShutdownInfo info(FinalShutdownReason::kUserRequest, GracefulShutdownAction::kReboot,
                         zx::msec(1000), zx::msec(500));
  const std::string json = info.ToJson();

  const std::optional<FinalShutdownInfo> parsed_info = FinalShutdownInfo::FromJson(json);
  ASSERT_TRUE(parsed_info.has_value());

  EXPECT_EQ(parsed_info->ToRebootReasonString(), info.ToRebootReasonString());
  EXPECT_EQ(parsed_info->Uptime(), info.Uptime());
  EXPECT_EQ(parsed_info->Runtime(), info.Runtime());
  EXPECT_EQ(parsed_info->ToGracefulShutdownAction(), info.ToGracefulShutdownAction());
}

TEST(FinalShutdownInfoTest, JsonSerializationSpontaneousDuringShutdown) {
  FinalShutdownInfo info(FinalShutdownReason::kSpontaneousRebootDuringShutdown,
                         GracefulShutdownAction::kRebootToBootloader, zx::msec(1000),
                         zx::msec(500));
  const std::string json = info.ToJson();

  const std::optional<FinalShutdownInfo> parsed_info = FinalShutdownInfo::FromJson(json);
  ASSERT_TRUE(parsed_info.has_value());

  EXPECT_EQ(parsed_info->ToRebootReasonString(), "SPONTANEOUS DURING SHUTDOWN");
  EXPECT_EQ(parsed_info->Uptime(), info.Uptime());
  EXPECT_EQ(parsed_info->Runtime(), info.Runtime());
  EXPECT_EQ(parsed_info->ToGracefulShutdownAction(), GracefulShutdownAction::kRebootToBootloader);
  EXPECT_EQ(parsed_info->ToCrashSignature(SpontaneousRebootReason::kHardReset),
            "fuchsia-hard-reset-during-shutdown");
}

TEST(FinalShutdownInfoTest, FromJsonFailsIfMissingReason) {
  const std::string json = R"({"uptime_ms": 1000})";
  EXPECT_EQ(FinalShutdownInfo::FromJson(json).ToRebootReasonString(), "NOT PARSEABLE");
}

TEST(FinalShutdownInfoTest, FromJsonFailsIfActionAndCriticalProcessPresent) {
  const std::string json = R"({
    "reason": "ROOT JOB TERMINATION",
    "graceful_action": "REBOOT",
    "critical_process": "test-critical-process"
  })";
  EXPECT_EQ(FinalShutdownInfo::FromJson(json).ToRebootReasonString(), "NOT PARSEABLE");
}

std::vector<FinalShutdownReason> AllFinalShutdownReasons() {
  std::vector<FinalShutdownReason> reasons;

  // Looping to max() over a switch statement without a default case will ensure that a developer
  // can't forget to test a new enum value. Values outside the range of the enum will safely fall
  // out of the switch statement.
  for (uint32_t i = 0; i <= static_cast<uint32_t>(std::numeric_limits<std::uint8_t>::max()); ++i) {
    const auto reason = static_cast<FinalShutdownReason>(i);

    switch (reason) {
      case FinalShutdownReason::kNotParseable:
      case FinalShutdownReason::kCold:
      case FinalShutdownReason::kBrownout:
      case FinalShutdownReason::kHwWatchdog:
      case FinalShutdownReason::kUserHardReset:
      case FinalShutdownReason::kSpontaneousReboot:
      case FinalShutdownReason::kSpontaneousRebootDuringShutdown:
      case FinalShutdownReason::kKernelPanic:
      case FinalShutdownReason::kOom:
      case FinalShutdownReason::kSwWatchdog:
      case FinalShutdownReason::kRootJobTermination:
      case FinalShutdownReason::kGenericGraceful:
      case FinalShutdownReason::kUnexpectedReasonGraceful:
      case FinalShutdownReason::kUserRequest:
      case FinalShutdownReason::kSystemUpdate:
      case FinalShutdownReason::kRetrySystemUpdate:
      case FinalShutdownReason::kHighTemperature:
      case FinalShutdownReason::kSessionFailure:
      case FinalShutdownReason::kSysmgrFailure:
      case FinalShutdownReason::kCriticalComponentFailure:
      case FinalShutdownReason::kFdr:
      case FinalShutdownReason::kZbiSwap:
      case FinalShutdownReason::kNetstackMigration:
      case FinalShutdownReason::kAndroidUnexpectedReason:
      case FinalShutdownReason::kAndroidNoReason:
      case FinalShutdownReason::kAndroidRescueParty:
      case FinalShutdownReason::kAndroidCriticalProcessFailure:
      case FinalShutdownReason::kDeveloperRequest:
      case FinalShutdownReason::kUserRequestDeviceStuck:
      case FinalShutdownReason::kSuspensionFailure:
      case FinalShutdownReason::kBatteryDrained:
      case FinalShutdownReason::kCriticalDriverFailure:
      case FinalShutdownReason::kPowerLevelTransitionStuck:
        reasons.push_back(reason);
        break;
    }
  }

  return reasons;
}

TEST(FinalShutdownInfoTest, AllReasonsParseable) {
  const std::vector<FinalShutdownReason> reasons = AllFinalShutdownReasons();
  ASSERT_FALSE(reasons.empty());

  for (const FinalShutdownReason reason : reasons) {
    const FinalShutdownInfo info(reason);
    const std::string json = info.ToJson();
    EXPECT_EQ(info.ToRebootReasonString(),
              FinalShutdownInfo::FromJson(json).ToRebootReasonString());
  }
}

TEST(FinalShutdownInfoTest, AllCrashReasonsHaveProgramNameAndSignature) {
  for (const FinalShutdownReason reason : AllFinalShutdownReasons()) {
    const FinalShutdownInfo info(reason);
    if (!info.IsCrash()) {
      continue;
    }

    SCOPED_TRACE(info.ToRebootReasonString());
    EXPECT_FALSE(info.ToCrashProgramName().empty());
    EXPECT_FALSE(info.ToCrashSignature(SpontaneousRebootReason::kSpontaneous).empty());
  }
}

TEST(FinalShutdownInfoTest, AllGracefulShutdownReasonsTested) {
  std::unordered_set<GracefulShutdownReason> tested_reasons;
  for (const GracefulNoReportTestParams& params : GracefulNoReportTestCases()) {
    if (params.reasons.size() == 1) {
      EXPECT_TRUE(tested_reasons.insert(params.reasons[0]).second)
          << "Duplicate test case for " << ToString(params.reasons[0]);
    }
  }
  for (const GracefulTestParams& params : GracefulTestCases()) {
    if (params.reasons.size() == 1) {
      EXPECT_TRUE(tested_reasons.insert(params.reasons[0]).second)
          << "Duplicate test case for " << ToString(params.reasons[0]);
    }
  }

  // Looping to uint8_t::max() over an exhaustive switch ensures that adding a new
  // GracefulShutdownReason requires adding a single-reason case to either
  // FinalShutdownInfoGracefulNoReportTest or FinalShutdownInfoGracefulTest.
  for (uint32_t i = 0; i <= static_cast<uint32_t>(std::numeric_limits<std::uint8_t>::max()); ++i) {
    const auto reason = static_cast<GracefulShutdownReason>(i);
    switch (reason) {
      case GracefulShutdownReason::kUserRequest:
      case GracefulShutdownReason::kSystemUpdate:
      case GracefulShutdownReason::kRetrySystemUpdate:
      case GracefulShutdownReason::kHighTemperature:
      case GracefulShutdownReason::kSessionFailure:
      case GracefulShutdownReason::kSysmgrFailure:
      case GracefulShutdownReason::kCriticalComponentFailure:
      case GracefulShutdownReason::kFdr:
      case GracefulShutdownReason::kZbiSwap:
      case GracefulShutdownReason::kOutOfMemory:
      case GracefulShutdownReason::kNetstackMigration:
      case GracefulShutdownReason::kAndroidUnexpectedReason:
      case GracefulShutdownReason::kAndroidNoReason:
      case GracefulShutdownReason::kAndroidRescueParty:
      case GracefulShutdownReason::kAndroidCriticalProcessFailure:
      case GracefulShutdownReason::kDeveloperRequest:
      case GracefulShutdownReason::kUserRequestDeviceStuck:
      case GracefulShutdownReason::kSuspensionFailure:
      case GracefulShutdownReason::kBatteryDrained:
      case GracefulShutdownReason::kCriticalDriverFailure:
      case GracefulShutdownReason::kPowerLevelTransitionStuck:
      case GracefulShutdownReason::kNotSupported:
      case GracefulShutdownReason::kNotParseable:
        EXPECT_TRUE(tested_reasons.contains(reason))
            << "Missing graceful shutdown test case for " << ToString(reason);
        break;
      case GracefulShutdownReason::kNotSet:
        // kNotSet is fatal in ConsolidateGracefulShutdownReasons().
        EXPECT_FALSE(tested_reasons.contains(reason));
        break;
    }
  }
}

}  // namespace
}  // namespace forensics::feedback
