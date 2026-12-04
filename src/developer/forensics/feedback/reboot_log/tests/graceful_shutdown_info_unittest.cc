// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/feedback/reboot_log/graceful_shutdown_info.h"

#include <fidl/fuchsia.hardware.power.statecontrol/cpp/fidl.h>

#include <cstdint>
#include <format>
#include <limits>
#include <unordered_set>
#include <vector>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/developer/forensics/testing/gpretty_printers.h"  // IWYU pragma: keep
#include "src/developer/forensics/testing/unit_test_fixture.h"
#include "src/lib/files/file.h"
#include "src/lib/files/path.h"
#include "src/lib/files/scoped_temp_dir.h"

namespace forensics {
namespace feedback {
namespace {

using ::fuchsia_hardware_power_statecontrol::ShutdownAction;
using ::fuchsia_hardware_power_statecontrol::ShutdownOptions;
using ::fuchsia_hardware_power_statecontrol::ShutdownReason;
using ::testing::ElementsAre;
using ::testing::ElementsAreArray;
using ::testing::IsEmpty;
using ::testing::TestParamInfo;
using ::testing::TestWithParam;
using ::testing::ValuesIn;

constexpr char kFilename[] = "graceful_shutdown_info.json";
constexpr zx::duration kDefaultUptime = zx::msec(65487494);
constexpr zx::duration kDefaultRuntime = zx::msec(64208920);
constexpr uint32_t kMaxFidlEnumOrdinal = std::numeric_limits<uint16_t>::max();

std::string BuildJsonWithEmptyReasons(const std::string_view action,
                                      const zx::duration uptime = kDefaultUptime,
                                      const zx::duration runtime = kDefaultRuntime) {
  // Use {{ and }} to escape the curly braces for std::format.
  return std::format(
      R"({{
    "action": "{}",
    "reasons": [],
    "uptime_ms": {},
    "runtime_ms": {}
}})",
      action, uptime.to_msecs(), runtime.to_msecs());
}

TEST(GracefulShutdownInfoTest, VerifyLegacyContentConversion) {
  // ToLegacyFileContentForTesting() & FromLegacyTxtFile() for shutdown reasons from
  // |power::statecontrol::ShutdownReason| should be reversible.

  const std::vector<GracefulShutdownReason> reasons = {
      GracefulShutdownReason::kUserRequest,
      GracefulShutdownReason::kSystemUpdate,
      GracefulShutdownReason::kRetrySystemUpdate,
      GracefulShutdownReason::kHighTemperature,
      GracefulShutdownReason::kSessionFailure,
      GracefulShutdownReason::kSysmgrFailure,
      GracefulShutdownReason::kCriticalComponentFailure,
      GracefulShutdownReason::kFdr,
      GracefulShutdownReason::kZbiSwap,
      GracefulShutdownReason::kNotSupported,
      GracefulShutdownReason::kNetstackMigration,
  };

  for (const GracefulShutdownReason reason : reasons) {
    EXPECT_THAT(FromLegacyTxtFile(ToLegacyFileContentForTesting({reason})),
                testing::ElementsAre(reason));
  }
}

TEST(GracefulShutdownInfoTest, VerifyLegacyContentConversionWithMultipleReasons) {
  // ToLegacyFileContentForTesting() & FromLegacyTxtFile() for shutdown reasons from
  // |power::statecontrol::ShutdownReason| should be reversible when there are multiple reasons.

  const std::vector<GracefulShutdownReason> reasons = {
      GracefulShutdownReason::kUserRequest,
      GracefulShutdownReason::kSystemUpdate,
      GracefulShutdownReason::kRetrySystemUpdate,
      GracefulShutdownReason::kHighTemperature,
      GracefulShutdownReason::kSessionFailure,
      GracefulShutdownReason::kSysmgrFailure,
      GracefulShutdownReason::kCriticalComponentFailure,
      GracefulShutdownReason::kFdr,
      GracefulShutdownReason::kZbiSwap,
      GracefulShutdownReason::kNotSupported,
      GracefulShutdownReason::kNetstackMigration,
  };

  // Verify all reasons at once.
  EXPECT_THAT(FromLegacyTxtFile(ToLegacyFileContentForTesting(reasons)),
              testing::ElementsAreArray(reasons));
}

TEST(GracefulShutdownInfoTest, VerifyLegacyContentConversionWithNoReasons) {
  // ToLegacyFileContentForTesting() & FromLegacyTxtFile() for shutdown reasons from
  // |power::statecontrol::ShutdownReason| should be reversible when there are no reasons.
  EXPECT_TRUE(FromLegacyTxtFile(ToLegacyFileContentForTesting({})).empty());
}

TEST(GracefulShutdownInfoTest, VerifyContentConversion) {
  // ToJson() & FromJson() for shutdown reasons from
  // |power::statecontrol::ShutdownReason| should be reversible.
  const std::vector<GracefulShutdownReason> reasons = {
      GracefulShutdownReason::kUserRequest,
      GracefulShutdownReason::kSystemUpdate,
      GracefulShutdownReason::kRetrySystemUpdate,
      GracefulShutdownReason::kHighTemperature,
      GracefulShutdownReason::kSessionFailure,
      GracefulShutdownReason::kSysmgrFailure,
      GracefulShutdownReason::kCriticalComponentFailure,
      GracefulShutdownReason::kFdr,
      GracefulShutdownReason::kZbiSwap,
      GracefulShutdownReason::kNotSupported,
      GracefulShutdownReason::kNetstackMigration,
      GracefulShutdownReason::kAndroidUnexpectedReason,
      GracefulShutdownReason::kAndroidNoReason,
      GracefulShutdownReason::kAndroidRescueParty,
      GracefulShutdownReason::kAndroidCriticalProcessFailure,
      GracefulShutdownReason::kDeveloperRequest,
      GracefulShutdownReason::kUserRequestDeviceStuck,
      GracefulShutdownReason::kBatteryDrained,
      GracefulShutdownReason::kSuspensionFailure,
      GracefulShutdownReason::kCriticalDriverFailure,
      GracefulShutdownReason::kPowerLevelTransitionStuck,
  };

  for (const GracefulShutdownReason reason : reasons) {
    EXPECT_THAT(
        FromJson(ToJson(GracefulShutdownAction::kReboot, {reason}, kDefaultUptime, kDefaultRuntime))
            .reasons,
        ElementsAre(reason));
  }
}

TEST(GracefulShutdownInfoTest, VerifyContentConversionWithMultipleReasons) {
  // ToJson() & FromJson() for shutdown reasons from
  // |power::statecontrol::ShutdownReason| should be reversible when there are multiple reasons.
  const std::vector<GracefulShutdownReason> reasons = {
      GracefulShutdownReason::kUserRequest,
      GracefulShutdownReason::kSystemUpdate,
      GracefulShutdownReason::kRetrySystemUpdate,
      GracefulShutdownReason::kHighTemperature,
      GracefulShutdownReason::kSessionFailure,
      GracefulShutdownReason::kSysmgrFailure,
      GracefulShutdownReason::kCriticalComponentFailure,
      GracefulShutdownReason::kFdr,
      GracefulShutdownReason::kZbiSwap,
      GracefulShutdownReason::kNotSupported,
      GracefulShutdownReason::kNetstackMigration,
      GracefulShutdownReason::kAndroidUnexpectedReason,
      GracefulShutdownReason::kAndroidNoReason,
      GracefulShutdownReason::kAndroidRescueParty,
      GracefulShutdownReason::kAndroidCriticalProcessFailure,
      GracefulShutdownReason::kDeveloperRequest,
      GracefulShutdownReason::kUserRequestDeviceStuck,
      GracefulShutdownReason::kBatteryDrained,
      GracefulShutdownReason::kSuspensionFailure,
      GracefulShutdownReason::kCriticalDriverFailure,
      GracefulShutdownReason::kPowerLevelTransitionStuck,
  };

  // Verify all reasons at once.
  EXPECT_THAT(
      FromJson(ToJson(GracefulShutdownAction::kReboot, reasons, kDefaultUptime, kDefaultRuntime))
          .reasons,
      ElementsAreArray(reasons));
}

struct ReadActionTestParam {
  std::string test_name;
  std::string input_action;
  GracefulShutdownAction expected_action;
};

class ReadActionTest : public UnitTestFixture,
                       public testing::WithParamInterface<ReadActionTestParam> {};

INSTANTIATE_TEST_SUITE_P(WithVariousShutdownActions, ReadActionTest,
                         ::testing::ValuesIn(std::vector<ReadActionTestParam>({
                             {
                                 "Poweroff",
                                 "POWEROFF",
                                 GracefulShutdownAction::kPoweroff,
                             },
                             {
                                 "Reboot",
                                 "REBOOT",
                                 GracefulShutdownAction::kReboot,
                             },
                             {
                                 "RebootToRecovery",
                                 "REBOOT_TO_RECOVERY",
                                 GracefulShutdownAction::kRebootToRecovery,
                             },
                             {
                                 "RebootToBootloader",
                                 "REBOOT_TO_BOOTLOADER",
                                 GracefulShutdownAction::kRebootToBootloader,
                             },
                             {
                                 "NotParseable",
                                 "SOMETHING_INVALID",
                                 GracefulShutdownAction::kNotParseable,
                             },
                         })),
                         [](const testing::TestParamInfo<ReadActionTestParam>& info) {
                           return info.param.test_name;
                         });

TEST_P(ReadActionTest, FromJson) {
  const ReadActionTestParam& param = GetParam();
  EXPECT_THAT(FromJson(BuildJsonWithEmptyReasons(param.input_action)).action,
              param.expected_action);
}

TEST(GracefulShutdownInfoTest, VerifyContentConversionWithNoReasons) {
  // ToJson() & FromJson() for shutdown reasons from
  // |power::statecontrol::ShutdownReason| should be reversible when there are no reasons.
  EXPECT_TRUE(FromJson(ToJson(GracefulShutdownAction::kReboot, /*reasons=*/{}, kDefaultUptime,
                              kDefaultRuntime))
                  .reasons.empty());
}

TEST(GracefulShutdownInfoTest, VerifyTimeConversion) {
  const GracefulShutdownInfo info =
      FromJson(ToJson(GracefulShutdownAction::kReboot, {GracefulShutdownReason::kUserRequest},
                      kDefaultUptime, kDefaultRuntime));
  EXPECT_EQ(info.uptime, kDefaultUptime);
  EXPECT_EQ(info.runtime, kDefaultRuntime);
}

struct MissingOrOutOfRangeTimeTestParam {
  std::string test_name;
  std::string json;
  std::optional<zx::duration> expected_uptime;
  std::optional<zx::duration> expected_runtime;
};

class MissingOrOutOfRangeTimeTest
    : public UnitTestFixture,
      public ::testing::WithParamInterface<MissingOrOutOfRangeTimeTestParam> {};

INSTANTIATE_TEST_SUITE_P(
    WithVariousTimes, MissingOrOutOfRangeTimeTest,
    ::testing::ValuesIn(std::vector<MissingOrOutOfRangeTimeTestParam>({
        {
            .test_name = "MissingBothTimes",
            .json = R"({ "action": "REBOOT", "reasons": [ "SYSTEM UPDATE" ] })",
            .expected_uptime = std::nullopt,
            .expected_runtime = std::nullopt,
        },
        {
            .test_name = "MissingRuntime",
            .json = R"({ "action": "REBOOT", "reasons": [ "SYSTEM UPDATE" ], "uptime_ms": 1234 })",
            .expected_uptime = zx::msec(1234),
            .expected_runtime = std::nullopt,
        },
        {
            .test_name = "MissingUptime",
            .json = R"({ "action": "REBOOT", "reasons": [ "SYSTEM UPDATE" ], "runtime_ms": 1098 })",
            .expected_uptime = std::nullopt,
            .expected_runtime = zx::msec(1098),
        },
        {
            .test_name = "ZeroTimes",
            .json =
                R"({ "action": "REBOOT", "reasons": [ "SYSTEM UPDATE" ], "uptime_ms": 0, "runtime_ms": 0 })",
            .expected_uptime = zx::msec(0),
            .expected_runtime = zx::msec(0),
        },
        {
            .test_name = "NegativeUptime",
            .json =
                R"({ "action": "REBOOT", "reasons": [ "SYSTEM UPDATE" ], "uptime_ms": -1, "runtime_ms": 1098 })",
            .expected_uptime = std::nullopt,
            .expected_runtime = zx::msec(1098),
        },
        {
            .test_name = "NegativeRuntime",
            .json =
                R"({ "action": "REBOOT", "reasons": [ "SYSTEM UPDATE" ], "uptime_ms": 1234, "runtime_ms": -1 })",
            .expected_uptime = zx::msec(1234),
            .expected_runtime = std::nullopt,
        },
        {
            .test_name = "UptimeExceedsInt64Max",
            .json =
                R"({ "action": "REBOOT", "reasons": [ "SYSTEM UPDATE" ], "uptime_ms": 9223372036854775808, "runtime_ms": 1098 })",
            .expected_uptime = std::nullopt,
            .expected_runtime = zx::msec(1098),
        },
        {
            .test_name = "RuntimeExceedsInt64Max",
            .json =
                R"({ "action": "REBOOT", "reasons": [ "SYSTEM UPDATE" ], "uptime_ms": 1234, "runtime_ms": 9223372036854775808 })",
            .expected_uptime = zx::msec(1234),
            .expected_runtime = std::nullopt,
        },
    })),
    [](const ::testing::TestParamInfo<MissingOrOutOfRangeTimeTestParam>& info) {
      return info.param.test_name;
    });

TEST_P(MissingOrOutOfRangeTimeTest, ParsesRemainingFields) {
  const MissingOrOutOfRangeTimeTestParam& param = GetParam();
  EXPECT_EQ(FromJson(param.json), (GracefulShutdownInfo{
                                      .action = GracefulShutdownAction::kReboot,
                                      .reasons = {GracefulShutdownReason::kSystemUpdate},
                                      .uptime = param.expected_uptime,
                                      .runtime = param.expected_runtime,
                                  }));
}

struct InvalidTimeSchemaTestParam {
  std::string test_name;
  std::string json;
};

class InvalidTimeSchemaTest : public UnitTestFixture,
                              public ::testing::WithParamInterface<InvalidTimeSchemaTestParam> {};

INSTANTIATE_TEST_SUITE_P(WithInvalidTimeTypes, InvalidTimeSchemaTest,
                         ::testing::ValuesIn(std::vector<InvalidTimeSchemaTestParam>({
                             {
                                 .test_name = "UptimeIsString",
                                 .json = R"({ "reasons": [], "uptime_ms": "1234" })",
                             },
                             {
                                 .test_name = "RuntimeIsString",
                                 .json = R"({ "reasons": [], "runtime_ms": "1098" })",
                             },
                             {
                                 .test_name = "UptimeIsFloat",
                                 .json = R"({ "reasons": [], "uptime_ms": 12.34 })",
                             },
                             {
                                 .test_name = "RuntimeIsArray",
                                 .json = R"({ "reasons": [], "runtime_ms": [] })",
                             },
                         })),
                         [](const ::testing::TestParamInfo<InvalidTimeSchemaTestParam>& info) {
                           return info.param.test_name;
                         });

TEST_P(InvalidTimeSchemaTest, ReturnsNotParseable) {
  const InvalidTimeSchemaTestParam& param = GetParam();
  EXPECT_EQ(FromJson(param.json), (GracefulShutdownInfo{
                                      .action = GracefulShutdownAction::kNotParseable,
                                      .reasons = {GracefulShutdownReason::kNotParseable},
                                  }));
}

TEST(GracefulShutdownInfoTest, MissingActionImpliesReboot) {
  // Devices updating from an older version of Fuchsia may not have the action included in the json.
  const GracefulShutdownInfo shutdown_info = FromJson(R"({ "reasons": [ "SYSTEM UPDATE" ] })");
  EXPECT_THAT(shutdown_info.reasons,
              testing::ElementsAreArray({GracefulShutdownReason::kSystemUpdate}));
  EXPECT_EQ(shutdown_info.action, GracefulShutdownAction::kReboot);
}

TEST(GracefulShutdownInfoTest, ActionIsNotAString) {
  EXPECT_EQ(FromJson(R"({ "action": [], "reasons" : [] })"),
            (GracefulShutdownInfo{
                .action = GracefulShutdownAction::kNotParseable,
                .reasons = {GracefulShutdownReason::kNotParseable},
            }));
}

TEST(GracefulShutdownInfoTest, ReasonsIsNotAnArray) {
  EXPECT_EQ(FromJson(R"({ "reasons" : "not-an-array" })"),
            (GracefulShutdownInfo{
                .action = GracefulShutdownAction::kNotParseable,
                .reasons = {GracefulShutdownReason::kNotParseable},
            }));
}

TEST(GracefulShutdownInfoTest, SpuriousField) {
  EXPECT_EQ(FromJson(R"({ "reasons" : [], "spurious_field": "spurious-value" })"),
            (GracefulShutdownInfo{
                .action = GracefulShutdownAction::kNotParseable,
                .reasons = {GracefulShutdownReason::kNotParseable},
            }));
}

struct ToGracefulShutdownActionTestParam {
  std::string test_name;
  ShutdownAction input_shutdown_action;
  GracefulShutdownAction output_reason;
};

class ToGracefulShutdownActionTest
    : public UnitTestFixture,
      public testing::WithParamInterface<ToGracefulShutdownActionTestParam> {};

INSTANTIATE_TEST_SUITE_P(WithVariousShutdownActions, ToGracefulShutdownActionTest,
                         ::testing::ValuesIn(std::vector<ToGracefulShutdownActionTestParam>({
                             {
                                 "Poweroff",
                                 ShutdownAction::kPoweroff,
                                 GracefulShutdownAction::kPoweroff,
                             },
                             {
                                 "Reboot",
                                 ShutdownAction::kReboot,
                                 GracefulShutdownAction::kReboot,
                             },
                             {
                                 "RebootToRecovery",
                                 ShutdownAction::kRebootToRecovery,
                                 GracefulShutdownAction::kRebootToRecovery,
                             },
                             {
                                 "RebootToBootloader",
                                 ShutdownAction::kRebootToBootloader,
                                 GracefulShutdownAction::kRebootToBootloader,
                             },
                             {
                                 "NotSupported",
                                 static_cast<ShutdownAction>(100u),
                                 GracefulShutdownAction::kNotSupported,
                             },
                         })),
                         [](const testing::TestParamInfo<ToGracefulShutdownActionTestParam>& info) {
                           return info.param.test_name;
                         });

TEST_P(ToGracefulShutdownActionTest, ToGracefulShutdownAction) {
  const ToGracefulShutdownActionTestParam& param = GetParam();

  ShutdownOptions options;
  options.action(param.input_shutdown_action);
  EXPECT_EQ(ToGracefulShutdownAction(options), param.output_reason);
}

TEST(GracefulShutdownInfoDeathTest, ToGracefulShutdownActionRequiresAction) {
  ASSERT_DEATH(ToGracefulShutdownAction(ShutdownOptions()), "");
}

struct ToGracefulShutdownReasonsTestParam {
  std::string test_name;
  ShutdownReason input_reason;
  GracefulShutdownReason expected_reason;
};

class ToGracefulShutdownReasonsTest : public TestWithParam<ToGracefulShutdownReasonsTestParam> {};

std::vector<ToGracefulShutdownReasonsTestParam> ToGracefulShutdownReasonsTestCases() {
  return {
      {
          .test_name = "UserRequest",
          .input_reason = ShutdownReason::kUserRequest,
          .expected_reason = GracefulShutdownReason::kUserRequest,
      },
      {
          .test_name = "DeveloperRequest",
          .input_reason = ShutdownReason::kDeveloperRequest,
          .expected_reason = GracefulShutdownReason::kDeveloperRequest,
      },
      {
          .test_name = "SystemUpdate",
          .input_reason = ShutdownReason::kSystemUpdate,
          .expected_reason = GracefulShutdownReason::kSystemUpdate,
      },
      {
          .test_name = "RetrySystemUpdate",
          .input_reason = ShutdownReason::kRetrySystemUpdate,
          .expected_reason = GracefulShutdownReason::kRetrySystemUpdate,
      },
      {
          .test_name = "HighTemperature",
          .input_reason = ShutdownReason::kHighTemperature,
          .expected_reason = GracefulShutdownReason::kHighTemperature,
      },
      {
          .test_name = "FactoryDataReset",
          .input_reason = ShutdownReason::kFactoryDataReset,
          .expected_reason = GracefulShutdownReason::kFdr,
      },
      {
          .test_name = "SessionFailure",
          .input_reason = ShutdownReason::kSessionFailure,
          .expected_reason = GracefulShutdownReason::kSessionFailure,
      },
      {
          .test_name = "CriticalComponentFailure",
          .input_reason = ShutdownReason::kCriticalComponentFailure,
          .expected_reason = GracefulShutdownReason::kCriticalComponentFailure,
      },
      {
          .test_name = "ZbiSwap",
          .input_reason = ShutdownReason::kZbiSwap,
          .expected_reason = GracefulShutdownReason::kZbiSwap,
      },
      {
          .test_name = "OutOfMemory",
          .input_reason = ShutdownReason::kOutOfMemory,
          .expected_reason = GracefulShutdownReason::kOutOfMemory,
      },
      {
          .test_name = "NetstackMigration",
          .input_reason = ShutdownReason::kNetstackMigration,
          .expected_reason = GracefulShutdownReason::kNetstackMigration,
      },
      {
          .test_name = "AndroidUnexpectedReason",
          .input_reason = ShutdownReason::kAndroidUnexpectedReason,
          .expected_reason = GracefulShutdownReason::kAndroidUnexpectedReason,
      },
      {
          .test_name = "AndroidRescueParty",
          .input_reason = ShutdownReason::kAndroidRescueParty,
          .expected_reason = GracefulShutdownReason::kAndroidRescueParty,
      },
      {
          .test_name = "AndroidCriticalProcessFailure",
          .input_reason = ShutdownReason::kAndroidCriticalProcessFailure,
          .expected_reason = GracefulShutdownReason::kAndroidCriticalProcessFailure,
      },
      {
          .test_name = "StarnixContainerNoReason",
          .input_reason = ShutdownReason::kStarnixContainerNoReason,
          .expected_reason = GracefulShutdownReason::kAndroidNoReason,
      },
      {
          .test_name = "UserRequestDeviceStuck",
          .input_reason = ShutdownReason::kUserRequestDeviceStuck,
          .expected_reason = GracefulShutdownReason::kUserRequestDeviceStuck,
      },
      {
          .test_name = "BatteryDrained",
          .input_reason = ShutdownReason::kBatteryDrained,
          .expected_reason = GracefulShutdownReason::kBatteryDrained,
      },
      {
          .test_name = "SuspensionFailure",
          .input_reason = ShutdownReason::kSuspensionFailure,
          .expected_reason = GracefulShutdownReason::kSuspensionFailure,
      },
      {
          .test_name = "CriticalDriverFailure",
          .input_reason = ShutdownReason::kCriticalDriverFailure,
          .expected_reason = GracefulShutdownReason::kCriticalDriverFailure,
      },
      {
          .test_name = "PowerLevelTransitionStuck",
          .input_reason = ShutdownReason::kPowerLevelTransitionStuck,
          .expected_reason = GracefulShutdownReason::kPowerLevelTransitionStuck,
      },
      {
          .test_name = "NotSupported",
          .input_reason = ShutdownReason::Unknown(),
          .expected_reason = GracefulShutdownReason::kNotSupported,
      },
  };
}

INSTANTIATE_TEST_SUITE_P(WithVariousShutdownReasons, ToGracefulShutdownReasonsTest,
                         ValuesIn(ToGracefulShutdownReasonsTestCases()),
                         [](const TestParamInfo<ToGracefulShutdownReasonsTestParam>& info) {
                           return info.param.test_name;
                         });

TEST_P(ToGracefulShutdownReasonsTest, ConvertsReason) {
  const ToGracefulShutdownReasonsTestParam& param = GetParam();

  ShutdownOptions options;
  options.reasons(std::vector<ShutdownReason>{param.input_reason});
  EXPECT_THAT(ToGracefulShutdownReasons(options), ElementsAre(param.expected_reason));
}

TEST(GracefulShutdownInfoTest, ToGracefulShutdownReasonsMissingReasons) {
  EXPECT_THAT(ToGracefulShutdownReasons(ShutdownOptions()), IsEmpty());
}

TEST(GracefulShutdownInfoTest, ToGracefulShutdownReasonsEmptyReasons) {
  ShutdownOptions options;
  options.reasons(std::vector<ShutdownReason>{});
  EXPECT_THAT(ToGracefulShutdownReasons(options), IsEmpty());
}

TEST(GracefulShutdownInfoTest, ToGracefulShutdownReasonsMultipleReasons) {
  ShutdownOptions options;
  options.reasons(std::vector<ShutdownReason>{
      ShutdownReason::kSystemUpdate,
      ShutdownReason::kNetstackMigration,
      ShutdownReason::Unknown(),
  });
  EXPECT_THAT(
      ToGracefulShutdownReasons(options),
      ElementsAre(GracefulShutdownReason::kSystemUpdate, GracefulShutdownReason::kNetstackMigration,
                  GracefulShutdownReason::kNotSupported));
}

TEST(GracefulShutdownInfoTest, ToGracefulShutdownReasonsHandlesAllKnownReasons) {
  std::unordered_set<uint32_t> tested_reasons;
  for (const ToGracefulShutdownReasonsTestParam& param : ToGracefulShutdownReasonsTestCases()) {
    const uint32_t ordinal = fidl::ToUnderlying(param.input_reason);
    EXPECT_TRUE(tested_reasons.insert(ordinal).second)
        << "Duplicate ToGracefulShutdownReasonsTest case for ordinal " << ordinal;
  }

  std::unordered_set<GracefulShutdownReason> seen_reasons;

  // ShutdownReason is a flexible FIDL enum with a uint32_t underlying type, so switch statements
  // require a default branch. Check every known ordinal up to kMaxFidlEnumOrdinal so adding a new
  // ShutdownReason without updating ToGracefulShutdownReasons() or its parameterized suite fails
  // this test.
  for (uint32_t i = 0; i <= kMaxFidlEnumOrdinal; ++i) {
    const ShutdownReason reason(i);
    if (reason.IsUnknown()) {
      continue;
    }

    SCOPED_TRACE(std::format("ShutdownReason ordinal {}", i));
    EXPECT_TRUE(tested_reasons.contains(i));

    ShutdownOptions options;
    options.reasons(std::vector<ShutdownReason>{reason});

    const std::vector<GracefulShutdownReason> converted = ToGracefulShutdownReasons(options);
    ASSERT_EQ(converted.size(), 1u);
    EXPECT_NE(converted[0], GracefulShutdownReason::kNotSet);
    EXPECT_NE(converted[0], GracefulShutdownReason::kNotSupported);
    EXPECT_NE(converted[0], GracefulShutdownReason::kNotParseable);
    EXPECT_TRUE(seen_reasons.insert(converted[0]).second);
  }
  EXPECT_FALSE(seen_reasons.empty());
}

struct ReasonTestParam {
  std::string test_name;
  GracefulShutdownReason input_shutdown_reason;
  std::string output_reason;
};

class WriteGracefulShutdownInfoTest : public UnitTestFixture {
 protected:
  std::string Path() { return files::JoinPath(tmp_dir_.path(), kFilename); }

  static std::string BuildJson(const std::string_view action, const std::string& reason,
                               const zx::duration uptime = kDefaultUptime,
                               const zx::duration runtime = kDefaultRuntime) {
    // Use {{ and }} to escape the curly braces for std::format.
    return std::format(
        R"({{
    "action": "{}",
    "reasons": [
        "{}"
    ],
    "uptime_ms": {},
    "runtime_ms": {}
}})",
        action, reason, uptime.to_msecs(), runtime.to_msecs());
  }

 private:
  files::ScopedTempDir tmp_dir_;
};

class WriteGracefulShutdownReasonsTest : public WriteGracefulShutdownInfoTest,
                                         public testing::WithParamInterface<ReasonTestParam> {};

INSTANTIATE_TEST_SUITE_P(WithVariousShutdownReasons, WriteGracefulShutdownReasonsTest,
                         ::testing::ValuesIn(std::vector<ReasonTestParam>({
                             {
                                 "UserRequest",
                                 GracefulShutdownReason::kUserRequest,
                                 "USER REQUEST",
                             },
                             {
                                 "SystemUpdate",
                                 GracefulShutdownReason::kSystemUpdate,
                                 "SYSTEM UPDATE",
                             },
                             {
                                 "RetrySystemUpdate",
                                 GracefulShutdownReason::kRetrySystemUpdate,
                                 "RETRY SYSTEM UPDATE",
                             },
                             {
                                 "HighTemperature",
                                 GracefulShutdownReason::kHighTemperature,
                                 "HIGH TEMPERATURE",
                             },
                             {
                                 "SessionFailure",
                                 GracefulShutdownReason::kSessionFailure,
                                 "SESSION FAILURE",
                             },
                             {
                                 "SystemFailure",
                                 GracefulShutdownReason::kSysmgrFailure,
                                 "SYSMGR FAILURE",
                             },
                             {
                                 "CriticalComponentFailure",
                                 GracefulShutdownReason::kCriticalComponentFailure,
                                 "CRITICAL COMPONENT FAILURE",
                             },
                             {
                                 "CriticalDriverFailure",
                                 GracefulShutdownReason::kCriticalDriverFailure,
                                 "CRITICAL DRIVER FAILURE",
                             },
                             {
                                 "FactoryDataReset",
                                 GracefulShutdownReason::kFdr,
                                 "FACTORY DATA RESET",
                             },
                             {
                                 "ZbiSwap",
                                 GracefulShutdownReason::kZbiSwap,
                                 "ZBI SWAP",
                             },
                             {
                                 "OutOfMemory",
                                 GracefulShutdownReason::kOutOfMemory,
                                 "OUT OF MEMORY",
                             },
                             {
                                 "NetstackMigration",
                                 GracefulShutdownReason::kNetstackMigration,
                                 "NETSTACK MIGRATION",
                             },
                             {
                                 "NotSupported",
                                 static_cast<GracefulShutdownReason>(100u),
                                 "NOT SUPPORTED",
                             },
                             {
                                 "AndroidUnexpectedReason",
                                 GracefulShutdownReason::kAndroidUnexpectedReason,
                                 "ANDROID UNEXPECTED REASON",
                             },
                             {
                                 "AndroidNoReason",
                                 GracefulShutdownReason::kAndroidNoReason,
                                 "ANDROID NO REASON",
                             },
                             {
                                 "AndroidRescueParty",
                                 GracefulShutdownReason::kAndroidRescueParty,
                                 "ANDROID RESCUE PARTY",
                             },
                             {
                                 "AndroidCriticalProcessFailure",
                                 GracefulShutdownReason::kAndroidCriticalProcessFailure,
                                 "ANDROID CRITICAL PROCESS FAILURE",
                             },
                             {
                                 "DeveloperRequest",
                                 GracefulShutdownReason::kDeveloperRequest,
                                 "DEVELOPER REQUEST",
                             },
                             {
                                 "UserRequestDeviceStuck",
                                 GracefulShutdownReason::kUserRequestDeviceStuck,
                                 "USER REQUEST DEVICE STUCK",
                             },
                             {
                                 "BatteryDrained",
                                 GracefulShutdownReason::kBatteryDrained,
                                 "BATTERY DRAINED",
                             },
                             {
                                 "SuspensionFailure",
                                 GracefulShutdownReason::kSuspensionFailure,
                                 "SUSPENSION FAILURE",
                             },
                             {
                                 "PowerLevelTransitionStuck",
                                 GracefulShutdownReason::kPowerLevelTransitionStuck,
                                 "POWER LEVEL TRANSITION STUCK",
                             },
                         })),
                         [](const testing::TestParamInfo<ReasonTestParam>& info) {
                           return info.param.test_name;
                         });

TEST_P(WriteGracefulShutdownReasonsTest, WritesReasons) {
  const ReasonTestParam& param = GetParam();

  WriteGracefulShutdownInfo(GracefulShutdownAction::kReboot, {param.input_shutdown_reason},
                            kDefaultUptime, kDefaultRuntime, Path());

  std::string contents;
  ASSERT_TRUE(files::ReadFileToString(Path(), &contents));
  EXPECT_EQ(contents, BuildJson(ToString(GracefulShutdownAction::kReboot), param.output_reason));

  RunLoopUntilIdle();
}

struct ActionTestParam {
  std::string test_name;
  GracefulShutdownAction input_shutdown_action;
  std::string output_action;
};

class WriteGracefulShutdownActionTest : public WriteGracefulShutdownInfoTest,
                                        public testing::WithParamInterface<ActionTestParam> {};

INSTANTIATE_TEST_SUITE_P(WithVariousShutdownActions, WriteGracefulShutdownActionTest,
                         ::testing::ValuesIn(std::vector<ActionTestParam>({
                             {
                                 "Poweroff",
                                 GracefulShutdownAction::kPoweroff,
                                 "POWEROFF",
                             },
                             {
                                 "Reboot",
                                 GracefulShutdownAction::kReboot,
                                 "REBOOT",
                             },
                             {
                                 "RebootToRecovery",
                                 GracefulShutdownAction::kRebootToRecovery,
                                 "REBOOT_TO_RECOVERY",
                             },
                             {
                                 "RebootToBootloader",
                                 GracefulShutdownAction::kRebootToBootloader,
                                 "REBOOT_TO_BOOTLOADER",
                             },
                             {
                                 "NotSupported",
                                 static_cast<GracefulShutdownAction>(100u),
                                 "NOT SUPPORTED",
                             },
                         })),
                         [](const testing::TestParamInfo<ActionTestParam>& info) {
                           return info.param.test_name;
                         });

TEST_P(WriteGracefulShutdownActionTest, WritesAction) {
  const ActionTestParam& param = GetParam();

  WriteGracefulShutdownInfo(param.input_shutdown_action, /*reasons=*/{}, kDefaultUptime,
                            kDefaultRuntime, Path());

  std::string contents;
  ASSERT_TRUE(files::ReadFileToString(Path(), &contents));
  EXPECT_EQ(contents, BuildJsonWithEmptyReasons(param.output_action));

  RunLoopUntilIdle();
}

}  // namespace
}  // namespace feedback
}  // namespace forensics
