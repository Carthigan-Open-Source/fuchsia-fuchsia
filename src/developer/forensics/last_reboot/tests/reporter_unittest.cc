// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/last_reboot/reporter.h"

#include <lib/fpromise/result.h>
#include <lib/inspect/cpp/vmo/types.h>
#include <lib/zx/time.h>
#include <zircon/errors.h>

#include <cstdint>
#include <limits>
#include <memory>
#include <optional>
#include <unordered_set>
#include <vector>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/developer/forensics/feedback/reboot_log/final_shutdown_info.h"
#include "src/developer/forensics/feedback/reboot_log/graceful_shutdown_info.h"
#include "src/developer/forensics/feedback/reboot_log/reboot_log.h"
#include "src/developer/forensics/testing/gpretty_printers.h"  // IWYU pragma: keep
#include "src/developer/forensics/testing/stubs/cobalt_logger_factory.h"
#include "src/developer/forensics/testing/stubs/crash_reporter.h"
#include "src/developer/forensics/testing/unit_test_fixture.h"
#include "src/developer/forensics/utils/cobalt/event.h"
#include "src/developer/forensics/utils/cobalt/logger.h"
#include "src/developer/forensics/utils/cobalt/metrics.h"
#include "src/lib/files/file.h"
#include "src/lib/files/path.h"
#include "src/lib/files/scoped_temp_dir.h"
#include "src/lib/fxl/strings/string_printf.h"
#include "src/lib/timekeeper/test_clock.h"

namespace forensics {
namespace last_reboot {
namespace {

using ::forensics::feedback::FinalShutdownInfo;
using ::forensics::feedback::FinalShutdownReason;
using ::forensics::feedback::GracefulShutdownAction;
using ::forensics::feedback::GracefulShutdownReason;
using ::forensics::feedback::SpontaneousRebootReason;
using ::forensics::feedback::ToJson;
using ::forensics::feedback::ToString;
using ::testing::IsEmpty;
using ::testing::TestParamInfo;
using ::testing::UnorderedElementsAreArray;
using ::testing::ValuesIn;
using ::testing::WithParamInterface;

constexpr char kHasReportedOnPath[] = "/tmp/has_reported_on_reboot_log.txt";
constexpr char kNoGracefulAction[] = "GRACEFUL SHUTDOWN ACTION: (NONE)";
constexpr char kNoGracefulReason[] = "GRACEFUL REBOOT REASONS: (NONE)";

struct UngracefulShutdownTestParam {
  std::string test_name;
  std::string zircon_reboot_log;
  std::string reboot_reason;

  std::string output_crash_signature;
  std::optional<zx::duration> output_uptime;
  std::optional<zx::duration> output_runtime;
  cobalt::LastRebootReason output_last_reboot_reason;
};

struct GracefulShutdownTestParam {
  std::string test_name;
  std::vector<GracefulShutdownReason> graceful_shutdown_reasons;
  cobalt::LastRebootReason output_last_reboot_reason;
};

struct GracefulShutdownWithCrashTestParam {
  std::string test_name;
  std::vector<GracefulShutdownReason> graceful_shutdown_reasons;
  std::optional<std::string> graceful_shutdown_info_contents;
  std::string reboot_reason;

  std::string output_crash_signature;
  cobalt::LastRebootReason output_last_reboot_reason;
  std::optional<std::string> output_graceful_action;
};

template <typename TestParam>
class ReporterTest : public UnitTestFixture, public WithParamInterface<TestParam> {
 public:
  ReporterTest()
      : cobalt_(dispatcher(), services(), &clock_),
        redactor_(new IdentityRedactor(inspect::BoolProperty())) {}

  void TearDown() override { files::DeletePath(kHasReportedOnPath, /*recursive=*/false); }

 protected:
  void SetUpCrashReporter(std::unique_ptr<stubs::CrashReporterBase> crash_reporter) {
    crash_reporter_ = std::move(crash_reporter);
  }

  void SetUpRedactor(std::unique_ptr<RedactorBase> redactor) { redactor_ = std::move(redactor); }

  void WriteZirconRebootLogContents(const std::string& contents) {
    FX_CHECK(tmp_dir_.NewTempFileWithData(contents, &zircon_reboot_log_path_));
  }

  void WriteGracefulShutdownInfoContents(const std::string& contents) {
    FX_CHECK(tmp_dir_.NewTempFileWithData(contents, &graceful_shutdown_info_path_));
  }

  void WriteLegacyGracefulRebootLogContents(const std::string& contents) {
    FX_CHECK(tmp_dir_.NewTempFileWithData(contents, &legacy_graceful_reboot_log_path_));
  }

  void SetAsFdr() { not_a_fdr_ = false; }

  void ReportOnRebootLog() {
    const feedback::RebootLog reboot_log = feedback::RebootLog::ParseRebootLog(
        zircon_reboot_log_path_, graceful_shutdown_info_path_, legacy_graceful_reboot_log_path_,
        /*last_log_timestamp=*/std::nullopt,
        /*previous_boot_kernel_log_path=*/"",
        /*previous_boot_serial_log_path=*/"",
        /*final_shutdown_info_path=*/"", not_a_fdr_,
        /*supports_user_initiated_poweroffs=*/false, /*first_component_instance=*/true,
        redactor_.get());
    ReportOn(reboot_log);
  }

  void ReportOn(const feedback::RebootLog& reboot_log) {
    Reporter reporter(dispatcher(), &cobalt_, redactor_.get(), crash_reporter_.get());
    reporter.ReportOn(reboot_log, /*delay=*/zx::sec(0), SpontaneousRebootReason::kSpontaneous);
    RunLoopUntilIdle();
  }

  std::string zircon_reboot_log_path_;
  std::string graceful_shutdown_info_path_;
  std::string legacy_graceful_reboot_log_path_;
  std::unique_ptr<stubs::CrashReporterBase> crash_reporter_;

 private:
  timekeeper::TestClock clock_;
  cobalt::Logger cobalt_;
  std::unique_ptr<RedactorBase> redactor_;
  files::ScopedTempDir tmp_dir_;
  bool not_a_fdr_{true};
};

using GenericReporterTest = ReporterTest<UngracefulShutdownTestParam /*does not matter*/>;

TEST_F(GenericReporterTest, Succeed_WellFormedRebootLog) {
  const zx::duration uptime = zx::msec(74715002);
  const zx::duration runtime = zx::msec(73415072);
  const feedback::FinalShutdownInfo final_shutdown_info(feedback::FinalShutdownReason::kKernelPanic,
                                                        uptime, runtime,
                                                        /*critical_process=*/std::nullopt);
  const feedback::RebootLog reboot_log(
      final_shutdown_info,
      "HW REBOOT REASON (WARM BOOT)\n\n"
      "ZIRCON REBOOT REASON (KERNEL PANIC)\n\nUPTIME (ms)\n74715002\nRUNTIME (ms)\n73415072",
      /*uptime_from_logs=*/false);

  SetUpCrashReporter(std::make_unique<stubs::CrashReporter>(stubs::CrashReporter::Expectations{
      .crash_signature = "fuchsia-kernel-panic",
      .reboot_log = reboot_log.RebootLogStr(),
      .uptime = final_shutdown_info.Uptime(),
      .runtime = final_shutdown_info.Runtime(),
      .is_fatal = true,
  }));
  SetUpCobaltServer(std::make_unique<stubs::CobaltLoggerFactory>(dispatcher()));

  ReportOn(reboot_log);

  EXPECT_THAT(ReceivedCobaltEvents(),
              UnorderedElementsAreArray({
                  cobalt::Event(cobalt::LastRebootReason::kKernelPanic, uptime.to_usecs()),
              }));
  EXPECT_TRUE(files::IsFile(kHasReportedOnPath));
}

TEST_F(GenericReporterTest, Succeed_RootJobTerminationRebootLog) {
  const zx::duration uptime = zx::msec(74715002);
  const zx::duration runtime = zx::msec(73415072);
  const feedback::FinalShutdownInfo final_shutdown_info(
      feedback::FinalShutdownReason::kRootJobTermination, uptime, runtime, "foo");
  const feedback::RebootLog reboot_log(
      final_shutdown_info,
      "HW REBOOT REASON (WARM BOOT)\n\n"
      "ZIRCON REBOOT REASON (USERSPACE ROOT JOB TERMINATION)\n\nUPTIME (ms)\n74715002\nRUNTIME (ms)\n73415072\n"
      "ROOT JOB TERMINATED BY CRITICAL PROCESS DEATH: foo (1)",
      /*uptime_from_logs=*/false);

  SetUpCrashReporter(std::make_unique<stubs::CrashReporter>(stubs::CrashReporter::Expectations{
      .crash_signature = "fuchsia-reboot-foo-terminated",
      .reboot_log = reboot_log.RebootLogStr(),
      .uptime = final_shutdown_info.Uptime(),
      .runtime = final_shutdown_info.Runtime(),
      .is_fatal = true,
  }));
  SetUpCobaltServer(std::make_unique<stubs::CobaltLoggerFactory>(dispatcher()));

  ReportOn(reboot_log);

  EXPECT_THAT(ReceivedCobaltEvents(),
              UnorderedElementsAreArray({
                  cobalt::Event(cobalt::LastRebootReason::kRootJobTermination, uptime.to_usecs()),
              }));
  EXPECT_TRUE(files::IsFile(kHasReportedOnPath));
}

TEST_F(GenericReporterTest, Succeed_SpontaneousDuringShutdown) {
  const std::string zircon_reboot_log =
      "HW REBOOT REASON (WARM BOOT)\n\n"
      "ZIRCON REBOOT REASON (UNKNOWN)\n\nUPTIME (ms)\n65487494\nRUNTIME (ms)\n64208920";
  WriteZirconRebootLogContents(zircon_reboot_log);
  WriteGracefulShutdownInfoContents(ToJson(GracefulShutdownAction::kRebootToBootloader,
                                           {GracefulShutdownReason::kDeveloperRequest},
                                           zx::msec(65487494), zx::msec(64208920)));

  SetUpCrashReporter(std::make_unique<stubs::CrashReporter>(stubs::CrashReporter::Expectations{
      .crash_signature = "fuchsia-spontaneous-reboot-during-shutdown",
      .reboot_log = fxl::StringPrintf("%s\nGRACEFUL SHUTDOWN ACTION: (REBOOT_TO_BOOTLOADER)\n"
                                      "GRACEFUL REBOOT REASONS: (DEVELOPER REQUEST)\n\n"
                                      "FINAL REBOOT REASON (SPONTANEOUS DURING SHUTDOWN)",
                                      zircon_reboot_log.c_str()),
      .uptime = zx::msec(65487494),
      .runtime = zx::msec(64208920),
      .is_fatal = true,
  }));
  SetUpCobaltServer(std::make_unique<stubs::CobaltLoggerFactory>(dispatcher()));

  ReportOnRebootLog();

  EXPECT_THAT(ReceivedCobaltEvents(),
              UnorderedElementsAreArray({
                  cobalt::Event(cobalt::LastRebootReason::kSpontaneousRebootDuringShutdown,
                                zx::msec(65487494).to_usecs()),
              }));
}

TEST_F(GenericReporterTest, Succeed_SpontaneousDuringShutdownAfterFdr) {
  const std::string zircon_reboot_log =
      "HW REBOOT REASON (WARM BOOT)\n\n"
      "ZIRCON REBOOT REASON (UNKNOWN)\n\nUPTIME (ms)\n65487494\nRUNTIME (ms)\n64208920";
  WriteZirconRebootLogContents(zircon_reboot_log);
  SetAsFdr();

  SetUpCrashReporter(std::make_unique<stubs::CrashReporter>(stubs::CrashReporter::Expectations{
      .crash_signature = "fuchsia-spontaneous-reboot-during-shutdown",
      .reboot_log =
          fxl::StringPrintf("%s\n%s\n%s\n\nFINAL REBOOT REASON (SPONTANEOUS DURING SHUTDOWN)",
                            zircon_reboot_log.c_str(), kNoGracefulAction, kNoGracefulReason),
      .uptime = zx::msec(65487494),
      .runtime = zx::msec(64208920),
      .is_fatal = true,
  }));
  SetUpCobaltServer(std::make_unique<stubs::CobaltLoggerFactory>(dispatcher()));

  ReportOnRebootLog();

  EXPECT_THAT(ReceivedCobaltEvents(),
              UnorderedElementsAreArray({
                  cobalt::Event(cobalt::LastRebootReason::kSpontaneousRebootDuringShutdown,
                                zx::msec(65487494).to_usecs()),
              }));
}

TEST_F(GenericReporterTest, Succeed_NoUptime) {
  const feedback::FinalShutdownInfo final_shutdown_info(
      feedback::FinalShutdownReason::kKernelPanic);
  const feedback::RebootLog reboot_log(
      final_shutdown_info, "HW REBOOT REASON (WARM BOOT)\n\nZIRCON REBOOT REASON (KERNEL PANIC)\n",
      /*uptime_from_logs=*/false);

  SetUpCrashReporter(std::make_unique<stubs::CrashReporter>(stubs::CrashReporter::Expectations{
      .crash_signature = "fuchsia-kernel-panic",
      .reboot_log = reboot_log.RebootLogStr(),
      .uptime = std::nullopt,
      .runtime = std::nullopt,
      .is_fatal = true,
  }));
  SetUpCobaltServer(std::make_unique<stubs::CobaltLoggerFactory>(dispatcher()));

  ReportOn(reboot_log);

  EXPECT_THAT(ReceivedCobaltEvents(),
              UnorderedElementsAreArray({
                  cobalt::Event(cobalt::LastRebootReason::kKernelPanic, /*duration=*/0u),
              }));
}

TEST_F(GenericReporterTest, Succeed_NoRuntime) {
  const zx::duration uptime = zx::msec(74715002);
  const feedback::FinalShutdownInfo final_shutdown_info(feedback::FinalShutdownReason::kKernelPanic,
                                                        uptime, std::nullopt,
                                                        /*critical_process=*/std::nullopt);
  const feedback::RebootLog reboot_log(
      final_shutdown_info,
      "HW REBOOT REASON (WARM BOOT)\n\nZIRCON REBOOT REASON (KERNEL PANIC)\n\nUPTIME (ms)\n74715002",
      /*uptime_from_logs=*/false);

  SetUpCrashReporter(std::make_unique<stubs::CrashReporter>(stubs::CrashReporter::Expectations{
      .crash_signature = "fuchsia-kernel-panic",
      .reboot_log = reboot_log.RebootLogStr(),
      .uptime = uptime,
      .runtime = std::nullopt,
      .is_fatal = true,
  }));
  SetUpCobaltServer(std::make_unique<stubs::CobaltLoggerFactory>(dispatcher()));

  ReportOn(reboot_log);

  EXPECT_THAT(
      ReceivedCobaltEvents(),
      UnorderedElementsAreArray({
          cobalt::Event(cobalt::LastRebootReason::kKernelPanic, /*duration=*/uptime.to_usecs()),
      }));
}

class SimpleRedactor : public RedactorBase {
 public:
  SimpleRedactor() : RedactorBase(inspect::BoolProperty()) {}

  std::string& Redact(std::string& text) override {
    text = "<REDACTED>";
    return text;
  }

  std::string& RedactJson(std::string& text) override { return Redact(text); }

  std::string UnredactedCanary() const override { return ""; }
  std::string RedactedCanary() const override { return ""; }
};

TEST_F(GenericReporterTest, Succeed_RedactsData) {
  const feedback::FinalShutdownInfo final_shutdown_info(
      feedback::FinalShutdownReason::kKernelPanic);
  const feedback::RebootLog reboot_log(
      final_shutdown_info, "HW REBOOT REASON (WARM BOOT)\n\nZIRCON REBOOT REASON (KERNEL PANIC)\n",
      /*uptime_from_logs=*/false);

  SetUpCrashReporter(std::make_unique<stubs::CrashReporter>(stubs::CrashReporter::Expectations{
      .crash_signature = "fuchsia-kernel-panic",
      .reboot_log = "<REDACTED>",
      .uptime = std::nullopt,
      .runtime = std::nullopt,
      .is_fatal = true,
  }));
  SetUpCobaltServer(std::make_unique<stubs::CobaltLoggerFactory>(dispatcher()));
  SetUpRedactor(std::make_unique<SimpleRedactor>());

  ReportOn(reboot_log);

  EXPECT_THAT(ReceivedCobaltEvents(),
              UnorderedElementsAreArray({
                  cobalt::Event(cobalt::LastRebootReason::kKernelPanic, /*duration=*/0u),
              }));
}

TEST_F(GenericReporterTest, Succeed_NoCrashReportFiledCleanReboot) {
  const zx::duration uptime = zx::msec(74715002);
  const zx::duration runtime = zx::msec(73415072);
  const feedback::FinalShutdownInfo final_shutdown_info(
      feedback::FinalShutdownReason::kGenericGraceful, uptime, runtime,
      /*critical_process=*/std::nullopt);
  const feedback::RebootLog reboot_log(
      final_shutdown_info,
      "HW REBOOT REASON (WARM BOOT)\n\n"
      "ZIRCON REBOOT REASON (NO CRASH)\n\nUPTIME (ms)\n74715002\nRUNTIME (ms)\n73415072",
      /*uptime_from_logs=*/false);

  SetUpCrashReporter(std::make_unique<stubs::CrashReporter>(stubs::CrashReporter::Expectations{
      .crash_signature = "fuchsia-shutdown-undetermined-userspace-reason",
      .reboot_log = reboot_log.RebootLogStr(),
      .uptime = uptime,
      .runtime = runtime,
      .is_fatal = true,
  }));
  SetUpCobaltServer(std::make_unique<stubs::CobaltLoggerFactory>(dispatcher()));

  ReportOn(reboot_log);

  EXPECT_THAT(ReceivedCobaltEvents(),
              UnorderedElementsAreArray({
                  cobalt::Event(cobalt::LastRebootReason::kGenericGraceful, uptime.to_usecs()),
              }));
}

TEST_F(GenericReporterTest, Succeed_NoCrashReportFiledColdReboot) {
  const feedback::FinalShutdownInfo final_shutdown_info(feedback::FinalShutdownReason::kCold);
  const feedback::RebootLog reboot_log(final_shutdown_info, "", /*uptime_from_logs=*/false);

  SetUpCrashReporter(std::make_unique<stubs::CrashReporterNoFileExpected>());
  SetUpCobaltServer(std::make_unique<stubs::CobaltLoggerFactory>(dispatcher()));

  ReportOn(reboot_log);

  EXPECT_THAT(ReceivedCobaltEvents(),
              UnorderedElementsAreArray({
                  cobalt::Event(cobalt::LastRebootReason::kCold, /*duration=*/0u),
              }));
}

TEST_F(GenericReporterTest, Fail_CrashReporterFailsToFile) {
  const zx::duration uptime = zx::msec(74715002);
  const zx::duration runtime = zx::msec(73415072);
  const feedback::FinalShutdownInfo final_shutdown_info(feedback::FinalShutdownReason::kKernelPanic,
                                                        uptime, runtime,
                                                        /*critical_process=*/std::nullopt);
  const feedback::RebootLog reboot_log(
      final_shutdown_info,
      "HW REBOOT REASON (WARM BOOT)\n\n"
      "ZIRCON REBOOT REASON (KERNEL PANIC)\n\nUPTIME (ms)\n74715002\nRUNTIME (ms)\n73415072",
      /*uptime_from_logs=*/false);
  SetUpCrashReporter(std::make_unique<stubs::CrashReporterAlwaysReturnsError>());
  SetUpCobaltServer(std::make_unique<stubs::CobaltLoggerFactory>(dispatcher()));

  ReportOn(reboot_log);

  EXPECT_THAT(ReceivedCobaltEvents(),
              UnorderedElementsAreArray({
                  cobalt::Event(cobalt::LastRebootReason::kKernelPanic, uptime.to_usecs()),
              }));
}

TEST_F(GenericReporterTest, Succeed_DoesNothingIfAlreadyReportedOn) {
  ASSERT_TRUE(files::WriteFile(kHasReportedOnPath, /*data=*/"", /*size=*/0));

  const feedback::FinalShutdownInfo final_shutdown_info(feedback::FinalShutdownReason::kKernelPanic,
                                                        /*uptime=*/zx::msec(74715002),
                                                        /*runtime=*/zx::msec(73415072),
                                                        /*critical_process=*/std::nullopt);
  const feedback::RebootLog reboot_log(
      final_shutdown_info,
      "HW REBOOT REASON (WARM BOOT)\n\n"
      "ZIRCON REBOOT REASON (KERNEL PANIC)\n\nUPTIME (ms)\n74715002\nRUNTIME (ms)\n73415072",
      /*uptime_from_logs=*/false);

  SetUpCrashReporter(std::make_unique<stubs::CrashReporterNoFileExpected>());
  SetUpCobaltServer(std::make_unique<stubs::CobaltLoggerFactory>(dispatcher()));

  ReportOn(reboot_log);

  EXPECT_THAT(ReceivedCobaltEvents(), IsEmpty());
}

TEST_F(GenericReporterTest, Succeed_FDR) {
  WriteZirconRebootLogContents(
      "HW REBOOT REASON (WARM BOOT)\n\n"
      "ZIRCON REBOOT REASON (NO CRASH)\n\nUPTIME (ms)\n65487494\nRUNTIME (ms)\n64208920");
  SetAsFdr();

  SetUpCrashReporter(std::make_unique<stubs::CrashReporterNoFileExpected>());
  SetUpCobaltServer(std::make_unique<stubs::CobaltLoggerFactory>(dispatcher()));

  ReportOnRebootLog();

  const zx::duration expected_uptime = zx::msec(65487494);
  EXPECT_THAT(
      ReceivedCobaltEvents(),
      UnorderedElementsAreArray({
          cobalt::Event(cobalt::LastRebootReason::kFactoryDataReset, expected_uptime.to_usecs()),
      }));
}

TEST_F(GenericReporterTest, ColdBoot) {
  SetUpCrashReporter(std::make_unique<stubs::CrashReporterNoFileExpected>());
  SetUpCobaltServer(std::make_unique<stubs::CobaltLoggerFactory>(dispatcher()));

  ReportOnRebootLog();

  EXPECT_THAT(ReceivedCobaltEvents(),
              UnorderedElementsAreArray({
                  cobalt::Event(cobalt::LastRebootReason::kCold, /*count=*/0u),
              }));
}

using UngracefulReporterTest = ReporterTest<UngracefulShutdownTestParam>;

std::vector<UngracefulShutdownTestParam> UngracefulShutdownTestCases() {
  return {
      {
          "KernelPanic",
          "HW REBOOT REASON (WARM BOOT)\n\n"
          "ZIRCON REBOOT REASON (KERNEL PANIC)\n\nUPTIME (ms)\n65487494\nRUNTIME (ms)\n64208920",
          "FINAL REBOOT REASON (KERNEL PANIC)",
          "fuchsia-kernel-panic",
          zx::msec(65487494),
          zx::msec(64208920),
          cobalt::LastRebootReason::kKernelPanic,
      },
      {
          "OOM",
          "HW REBOOT REASON (WARM BOOT)\n\n"
          "ZIRCON REBOOT REASON (OOM)\n\nUPTIME (ms)\n65487494\nRUNTIME (ms)\n64208920",
          "FINAL REBOOT REASON (OOM)",
          "fuchsia-oom",
          zx::msec(65487494),
          zx::msec(64208920),
          cobalt::LastRebootReason::kSystemOutOfMemory,
      },
      {
          "Spontaneous",
          "HW REBOOT REASON (WARM BOOT)\n\n"
          "ZIRCON REBOOT REASON (UNKNOWN)\n\nUPTIME (ms)\n65487494\nRUNTIME (ms)\n64208920",
          "FINAL REBOOT REASON (SPONTANEOUS)",
          "fuchsia-spontaneous-reboot",
          zx::msec(65487494),
          zx::msec(64208920),
          cobalt::LastRebootReason::kBriefPowerLoss,
      },
      {
          "SoftwareWatchdogTimeout",
          "HW REBOOT REASON (WARM BOOT)\n\n"
          "ZIRCON REBOOT REASON (SW WATCHDOG)\n\nUPTIME (ms)\n65487494\nRUNTIME (ms)\n64208920",
          "FINAL REBOOT REASON (SOFTWARE WATCHDOG TIMEOUT)",
          "fuchsia-sw-watchdog-timeout",
          zx::msec(65487494),
          zx::msec(64208920),
          cobalt::LastRebootReason::kSoftwareWatchdogTimeout,
      },
      {
          "HardwareWatchdogTimeout",
          "HW REBOOT REASON (HW WATCHDOG)\n\nZIRCON REBOOT REASON (UNKNOWN)\n\nUPTIME (ms)\n65487494\nRUNTIME (ms)\n64208920",
          "FINAL REBOOT REASON (HARDWARE WATCHDOG TIMEOUT)",
          "fuchsia-hw-watchdog-timeout",
          zx::msec(65487494),
          zx::msec(64208920),
          cobalt::LastRebootReason::kHardwareWatchdogTimeout,
      },
      {
          "BrownoutPower",
          "HW REBOOT REASON (BROWNOUT)\n\nZIRCON REBOOT REASON (UNKNOWN)\n\nUPTIME (ms)\n65487494\nRUNTIME (ms)\n64208920",
          "FINAL REBOOT REASON (BROWNOUT)",
          "fuchsia-brownout",
          zx::msec(65487494),
          zx::msec(64208920),
          cobalt::LastRebootReason::kBrownout,
      },
      {
          "UserHardReset",
          "HW REBOOT REASON (USER HARD RESET)\n\n"
          "ZIRCON REBOOT REASON (UNKNOWN)\n\nUPTIME (ms)\n65487494\nRUNTIME (ms)\n64208920",
          "FINAL REBOOT REASON (USER HARD RESET)",
          "fuchsia-hard-reset-user-requested",
          zx::msec(65487494),
          zx::msec(64208920),
          cobalt::LastRebootReason::kUserHardReset,
      },
      {
          "RootJobTermination",
          "HW REBOOT REASON (WARM BOOT)\n\n"
          "ZIRCON REBOOT REASON (USERSPACE ROOT JOB TERMINATION)\n\nUPTIME (ms)\n65487494\nRUNTIME (ms)\n64208920",
          "FINAL REBOOT REASON (ROOT JOB TERMINATION)",
          "fuchsia-root-job-termination",
          zx::msec(65487494),
          zx::msec(64208920),
          cobalt::LastRebootReason::kRootJobTermination,
      },
      {
          "RootJobTerminationWithCriticalProcess",
          "HW REBOOT REASON (WARM BOOT)\n\n"
          "ZIRCON REBOOT REASON (USERSPACE ROOT JOB TERMINATION)\n\nUPTIME (ms)\n65487494\nRUNTIME (ms)\n64208920\n"
          "ROOT JOB TERMINATED BY CRITICAL PROCESS DEATH: foo (1)",
          "FINAL REBOOT REASON (ROOT JOB TERMINATION)",
          "fuchsia-reboot-foo-terminated",
          zx::msec(65487494),
          zx::msec(64208920),
          cobalt::LastRebootReason::kRootJobTermination,
      },
      {
          "NotParseable",
          "NOT PARSEABLE",
          "FINAL REBOOT REASON (NOT PARSEABLE)",
          "fuchsia-reboot-log-not-parseable",
          std::nullopt,
          std::nullopt,
          cobalt::LastRebootReason::kUnknown,
      },
  };
}

INSTANTIATE_TEST_SUITE_P(WithVariousRebootLogs, UngracefulReporterTest,
                         ValuesIn(UngracefulShutdownTestCases()),
                         [](const TestParamInfo<UngracefulShutdownTestParam>& info) {
                           return info.param.test_name;
                         });

TEST_P(UngracefulReporterTest, Succeed) {
  const UngracefulShutdownTestParam& param = GetParam();

  WriteZirconRebootLogContents(param.zircon_reboot_log);
  SetUpCrashReporter(std::make_unique<stubs::CrashReporter>(stubs::CrashReporter::Expectations{
      .crash_signature = param.output_crash_signature,
      .reboot_log =
          fxl::StringPrintf("%s\n%s\n%s\n\n%s", param.zircon_reboot_log.c_str(), kNoGracefulAction,
                            kNoGracefulReason, param.reboot_reason.c_str()),
      .uptime = param.output_uptime,
      .runtime = param.output_runtime,
      .is_fatal = true,
  }));
  SetUpCobaltServer(std::make_unique<stubs::CobaltLoggerFactory>(dispatcher()));

  ReportOnRebootLog();

  const zx::duration expected_uptime =
      (param.output_uptime.has_value()) ? param.output_uptime.value() : zx::usec(0);
  EXPECT_THAT(ReceivedCobaltEvents(),
              UnorderedElementsAreArray({
                  cobalt::Event(param.output_last_reboot_reason, expected_uptime.to_usecs()),
              }));
}

using GracefulReporterTest = ReporterTest<GracefulShutdownTestParam>;

std::vector<GracefulShutdownTestParam> GracefulShutdownTestCases() {
  return {
      {
          .test_name = "UserRequest",
          .graceful_shutdown_reasons = {GracefulShutdownReason::kUserRequest},
          .output_last_reboot_reason = cobalt::LastRebootReason::kUserRequest,
      },
      {
          .test_name = "SystemUpdate",
          .graceful_shutdown_reasons = {GracefulShutdownReason::kSystemUpdate},
          .output_last_reboot_reason = cobalt::LastRebootReason::kSystemUpdate,
      },
      {
          .test_name = "ZbiSwap",
          .graceful_shutdown_reasons = {GracefulShutdownReason::kZbiSwap},
          .output_last_reboot_reason = cobalt::LastRebootReason::kZbiSwap,
      },
      {
          .test_name = "GracefulFdr",
          .graceful_shutdown_reasons = {GracefulShutdownReason::kFdr},
          .output_last_reboot_reason = cobalt::LastRebootReason::kFactoryDataReset,
      },
      {
          .test_name = "NetstackMigration",
          .graceful_shutdown_reasons = {GracefulShutdownReason::kNetstackMigration},
          .output_last_reboot_reason = cobalt::LastRebootReason::kNetstackMigration,
      },
      {
          .test_name = "SystemUpdateAndNetstackMigration",
          .graceful_shutdown_reasons = {
              GracefulShutdownReason::kSystemUpdate,
              GracefulShutdownReason::kNetstackMigration,
          },
          .output_last_reboot_reason = cobalt::LastRebootReason::kSystemUpdate,
      },
      {
          .test_name = "AndroidNoReason",
          .graceful_shutdown_reasons = {GracefulShutdownReason::kAndroidNoReason},
          .output_last_reboot_reason = cobalt::LastRebootReason::kAndroidNoReason,
      },
      {
          .test_name = "DeveloperRequest",
          .graceful_shutdown_reasons = {GracefulShutdownReason::kDeveloperRequest},
          .output_last_reboot_reason = cobalt::LastRebootReason::kDeveloperRequest,
      },
      {
          .test_name = "BatteryDrained",
          .graceful_shutdown_reasons = {GracefulShutdownReason::kBatteryDrained},
          .output_last_reboot_reason = cobalt::LastRebootReason::kBatteryDrained,
      },
  };
}

INSTANTIATE_TEST_SUITE_P(WithVariousRebootLogs, GracefulReporterTest,
                         ValuesIn(GracefulShutdownTestCases()),
                         [](const TestParamInfo<GracefulShutdownTestParam>& info) {
                           return info.param.test_name;
                         });

TEST_P(GracefulReporterTest, Succeed) {
  const GracefulShutdownTestParam& param = GetParam();

  WriteZirconRebootLogContents(
      "HW REBOOT REASON (WARM BOOT)\n\n"
      "ZIRCON REBOOT REASON (NO CRASH)\n\nUPTIME (ms)\n65487494\nRUNTIME (ms)\n64208920");
  WriteGracefulShutdownInfoContents(ToJson(GracefulShutdownAction::kReboot,
                                           param.graceful_shutdown_reasons, zx::msec(65487494),
                                           zx::msec(64208920)));

  SetUpCrashReporter(std::make_unique<stubs::CrashReporterNoFileExpected>());
  SetUpCobaltServer(std::make_unique<stubs::CobaltLoggerFactory>(dispatcher()));

  ReportOnRebootLog();

  const zx::duration expected_uptime = zx::msec(65487494);
  EXPECT_THAT(ReceivedCobaltEvents(),
              UnorderedElementsAreArray({
                  cobalt::Event(param.output_last_reboot_reason, expected_uptime.to_usecs()),
              }));
}

using GracefulWithCrashReporterTest = ReporterTest<GracefulShutdownWithCrashTestParam>;

std::vector<GracefulShutdownWithCrashTestParam> GracefulShutdownWithCrashTestCases() {
  return {
      {
          .test_name = "SessionFailure",
          .graceful_shutdown_reasons = {GracefulShutdownReason::kSessionFailure},
          .reboot_reason = "FINAL REBOOT REASON (SESSION FAILURE)",
          .output_crash_signature = "fuchsia-session-failure",
          .output_last_reboot_reason = cobalt::LastRebootReason::kSessionFailure,
      },
      {
          .test_name = "OOM",
          .graceful_shutdown_reasons = {GracefulShutdownReason::kOutOfMemory},
          .reboot_reason = "FINAL REBOOT REASON (OOM)",
          .output_crash_signature = "fuchsia-oom",
          .output_last_reboot_reason = cobalt::LastRebootReason::kSystemOutOfMemory,
      },
      {
          .test_name = "SysmgrFailure",
          .graceful_shutdown_reasons = {GracefulShutdownReason::kSysmgrFailure},
          .reboot_reason = "FINAL REBOOT REASON (SYSMGR FAILURE)",
          .output_crash_signature = "fuchsia-sysmgr-failure",
          .output_last_reboot_reason = cobalt::LastRebootReason::kSysmgrFailure,
      },
      {
          .test_name = "CriticalComponentFailure",
          .graceful_shutdown_reasons = {GracefulShutdownReason::kCriticalComponentFailure},
          .reboot_reason = "FINAL REBOOT REASON (CRITICAL COMPONENT FAILURE)",
          .output_crash_signature = "fuchsia-critical-component-failure",
          .output_last_reboot_reason = cobalt::LastRebootReason::kCriticalComponentFailure,
      },
      {
          .test_name = "CriticalDriverFailure",
          .graceful_shutdown_reasons = {GracefulShutdownReason::kCriticalDriverFailure},
          .reboot_reason = "FINAL REBOOT REASON (CRITICAL DRIVER FAILURE)",
          .output_crash_signature = "fuchsia-critical-driver-failure",
          .output_last_reboot_reason = cobalt::LastRebootReason::kCriticalDriverFailure,
      },
      {
          .test_name = "RetrySystemUpdate",
          .graceful_shutdown_reasons = {GracefulShutdownReason::kRetrySystemUpdate},
          .reboot_reason = "FINAL REBOOT REASON (RETRY SYSTEM UPDATE)",
          .output_crash_signature = "fuchsia-retry-system-update",
          .output_last_reboot_reason = cobalt::LastRebootReason::kRetrySystemUpdate,
      },
      {
          .test_name = "HighTemperature",
          .graceful_shutdown_reasons = {GracefulShutdownReason::kHighTemperature},
          .reboot_reason = "FINAL REBOOT REASON (HIGH TEMPERATURE)",
          .output_crash_signature = "fuchsia-shutdown-high-temperature",
          .output_last_reboot_reason = cobalt::LastRebootReason::kHighTemperature,
      },
      {
          .test_name = "UnexpectedReasonGraceful",
          .graceful_shutdown_reasons = {
              GracefulShutdownReason::kAndroidCriticalProcessFailure,
              GracefulShutdownReason::kSessionFailure,
          },
          .reboot_reason = "FINAL REBOOT REASON (UNEXPECTED REASON GRACEFUL)",
          .output_crash_signature = "fuchsia-shutdown-unexpected-userspace-reason",
          .output_last_reboot_reason = cobalt::LastRebootReason::kUnexpectedReasonGraceful,
      },
      {
          .test_name = "AndroidUnexpectedReason",
          .graceful_shutdown_reasons = {GracefulShutdownReason::kAndroidUnexpectedReason},
          .reboot_reason = "FINAL REBOOT REASON (ANDROID UNEXPECTED REASON)",
          .output_crash_signature = "fuchsia-shutdown-android-unexpected-reason",
          .output_last_reboot_reason = cobalt::LastRebootReason::kAndroidUnexpectedReason,
      },
      {
          .test_name = "AndroidRescueParty",
          .graceful_shutdown_reasons = {GracefulShutdownReason::kAndroidRescueParty},
          .reboot_reason = "FINAL REBOOT REASON (ANDROID RESCUE PARTY)",
          .output_crash_signature = "fuchsia-shutdown-android-rescue-party",
          .output_last_reboot_reason = cobalt::LastRebootReason::kAndroidRescueParty,
      },
      {
          .test_name = "AndroidCriticalProcessFailure",
          .graceful_shutdown_reasons = {GracefulShutdownReason::kAndroidCriticalProcessFailure},
          .reboot_reason = "FINAL REBOOT REASON (ANDROID CRITICAL PROCESS FAILURE)",
          .output_crash_signature = "fuchsia-shutdown-android-critical-process-failure",
          .output_last_reboot_reason = cobalt::LastRebootReason::kAndroidCriticalProcessFailure,
      },
      {
          .test_name = "UserRequestDeviceStuck",
          .graceful_shutdown_reasons = {GracefulShutdownReason::kUserRequestDeviceStuck},
          .reboot_reason = "FINAL REBOOT REASON (USER REQUEST DEVICE STUCK)",
          .output_crash_signature = "fuchsia-shutdown-user-request-device-stuck",
          .output_last_reboot_reason = cobalt::LastRebootReason::kUserRequestDeviceStuck,
      },
      {
          .test_name = "SuspensionFailure",
          .graceful_shutdown_reasons = {GracefulShutdownReason::kSuspensionFailure},
          .reboot_reason = "FINAL REBOOT REASON (SUSPENSION FAILURE)",
          .output_crash_signature = "fuchsia-shutdown-suspension-failure",
          .output_last_reboot_reason = cobalt::LastRebootReason::kSuspensionFailure,
      },
      {
          .test_name = "PowerLevelTransitionStuck",
          .graceful_shutdown_reasons = {GracefulShutdownReason::kPowerLevelTransitionStuck},
          .reboot_reason = "FINAL REBOOT REASON (POWER LEVEL TRANSITION STUCK)",
          .output_crash_signature = "fuchsia-shutdown-power-level-transition-stuck",
          .output_last_reboot_reason = cobalt::LastRebootReason::kPowerLevelTransitionStuck,
      },
      {
          .test_name = "NotSupported",
          .graceful_shutdown_reasons = {GracefulShutdownReason::kNotSupported},
          .reboot_reason = "FINAL REBOOT REASON (GENERIC GRACEFUL)",
          .output_crash_signature = "fuchsia-shutdown-undetermined-userspace-reason",
          .output_last_reboot_reason = cobalt::LastRebootReason::kGenericGraceful,
      },
      {
          .test_name = "NotParseable",
          .graceful_shutdown_reasons = {GracefulShutdownReason::kNotParseable},
          .graceful_shutdown_info_contents = R"({"reasons": [ "NOT PARSEABLE REASON" ] })",
          .reboot_reason = "FINAL REBOOT REASON (GENERIC GRACEFUL)",
          .output_crash_signature = "fuchsia-shutdown-undetermined-userspace-reason",
          .output_last_reboot_reason = cobalt::LastRebootReason::kGenericGraceful,
      },
      {
          .test_name = "None",
          .graceful_shutdown_reasons = {},
          .reboot_reason = "FINAL REBOOT REASON (GENERIC GRACEFUL)",
          .output_crash_signature = "fuchsia-shutdown-undetermined-userspace-reason",
          .output_last_reboot_reason = cobalt::LastRebootReason::kGenericGraceful,
      },
      {
          .test_name = "InvalidSchema",
          .graceful_shutdown_reasons = {GracefulShutdownReason::kNotParseable},
          .graceful_shutdown_info_contents = R"({ "reasons": "not-an-array" })",
          .reboot_reason = "FINAL REBOOT REASON (GENERIC GRACEFUL)",
          .output_crash_signature = "fuchsia-shutdown-undetermined-userspace-reason",
          .output_last_reboot_reason = cobalt::LastRebootReason::kGenericGraceful,
          .output_graceful_action = "NOT PARSEABLE",
      },
  };
}

INSTANTIATE_TEST_SUITE_P(WithVariousRebootLogs, GracefulWithCrashReporterTest,
                         ValuesIn(GracefulShutdownWithCrashTestCases()),
                         [](const TestParamInfo<GracefulShutdownWithCrashTestParam>& info) {
                           return info.param.test_name;
                         });

TEST_P(GracefulWithCrashReporterTest, Succeed) {
  const GracefulShutdownWithCrashTestParam& param = GetParam();
  const zx::duration output_uptime = zx::msec(65487494);
  const zx::duration output_runtime = zx::msec(64208920);

  const std::string zircon_reboot_log = fxl::StringPrintf(
      "HW REBOOT REASON (WARM BOOT)\n\n"
      "ZIRCON REBOOT REASON (NO CRASH)\n\nUPTIME (ms)\n%lu\nRUNTIME (ms)\n%lu",
      output_uptime.to_msecs(), output_runtime.to_secs());
  WriteZirconRebootLogContents(zircon_reboot_log);

  const std::string graceful_shutdown_info_contents =
      param.graceful_shutdown_info_contents.has_value()
          ? *param.graceful_shutdown_info_contents
          : ToJson(GracefulShutdownAction::kReboot, param.graceful_shutdown_reasons, output_uptime,
                   output_runtime);
  WriteGracefulShutdownInfoContents(graceful_shutdown_info_contents);

  const std::string output_graceful_action = param.output_graceful_action.value_or("REBOOT");
  SetUpCrashReporter(std::make_unique<stubs::CrashReporter>(stubs::CrashReporter::Expectations{
      .crash_signature = param.output_crash_signature,
      .reboot_log = fxl::StringPrintf(
          "%s\nGRACEFUL SHUTDOWN ACTION: (%s)\nGRACEFUL REBOOT REASONS: (%s)\n\n%s",
          zircon_reboot_log.c_str(), output_graceful_action.c_str(),
          feedback::ToRawStrings(param.graceful_shutdown_reasons).c_str(),
          param.reboot_reason.c_str()),
      .uptime = output_uptime,
      .runtime = output_runtime,
      .is_fatal = true,
  }));
  SetUpCobaltServer(std::make_unique<stubs::CobaltLoggerFactory>(dispatcher()));

  ReportOnRebootLog();

  EXPECT_THAT(ReceivedCobaltEvents(),
              UnorderedElementsAreArray({
                  cobalt::Event(param.output_last_reboot_reason, output_uptime.to_usecs()),
              }));
}

TEST_P(GracefulWithCrashReporterTest, SucceedForLegacyFile) {
  const GracefulShutdownWithCrashTestParam& param = GetParam();
  const zx::duration output_uptime = zx::msec(65487494);
  const zx::duration output_runtime = zx::msec(64208920);

  const std::string zircon_reboot_log = fxl::StringPrintf(
      "HW REBOOT REASON (WARM BOOT)\n\n"
      "ZIRCON REBOOT REASON (NO CRASH)\n\nUPTIME (ms)\n%lu\nRUNTIME (ms)\n%lu",
      output_uptime.to_msecs(), output_runtime.to_secs());
  WriteZirconRebootLogContents(zircon_reboot_log);

  if (!param.graceful_shutdown_reasons.empty()) {
    WriteLegacyGracefulRebootLogContents(ToRawStrings(param.graceful_shutdown_reasons));
  }

  SetUpCrashReporter(std::make_unique<stubs::CrashReporter>(stubs::CrashReporter::Expectations{
      .crash_signature = param.output_crash_signature,
      .reboot_log = fxl::StringPrintf(
          "%s\nGRACEFUL SHUTDOWN ACTION: (%s)\nGRACEFUL REBOOT REASONS: (%s)\n\n%s",
          zircon_reboot_log.c_str(),
          // The legacy file didn't store the action, so it's inferred from the reasons both
          // here and in the production code.
          param.graceful_shutdown_reasons.empty() ? "NONE" : "REBOOT",
          feedback::ToRawStrings(param.graceful_shutdown_reasons).c_str(),
          param.reboot_reason.c_str()),
      .uptime = output_uptime,
      .runtime = output_runtime,
      .is_fatal = true,
  }));
  SetUpCobaltServer(std::make_unique<stubs::CobaltLoggerFactory>(dispatcher()));

  ReportOnRebootLog();

  EXPECT_THAT(ReceivedCobaltEvents(),
              UnorderedElementsAreArray({
                  cobalt::Event(param.output_last_reboot_reason, output_uptime.to_usecs()),
              }));
}

TEST(ReporterReasonCoverageTest, AllFinalShutdownReasonsTested) {
  std::unordered_set<cobalt::LastRebootReason> ungraceful_cobalt_reasons;
  for (const UngracefulShutdownTestParam& param : UngracefulShutdownTestCases()) {
    ungraceful_cobalt_reasons.insert(param.output_last_reboot_reason);
  }

  std::unordered_set<cobalt::LastRebootReason> graceful_no_crash_cobalt_reasons;
  for (const GracefulShutdownTestParam& param : GracefulShutdownTestCases()) {
    graceful_no_crash_cobalt_reasons.insert(param.output_last_reboot_reason);
  }

  std::unordered_set<cobalt::LastRebootReason> graceful_crash_cobalt_reasons;
  for (const GracefulShutdownWithCrashTestParam& param : GracefulShutdownWithCrashTestCases()) {
    graceful_crash_cobalt_reasons.insert(param.output_last_reboot_reason);
  }

  std::unordered_set<cobalt::LastRebootReason> seen_cobalt_reasons;
  const auto extract_unique_cobalt_reason = [&](const FinalShutdownReason reason) {
    const FinalShutdownInfo info(reason);
    const cobalt::LastRebootReason cobalt_reason = info.ToCobaltLastRebootReason();
    EXPECT_TRUE(seen_cobalt_reasons.insert(cobalt_reason).second)
        << "Duplicate Cobalt reason for " << info.ToRebootReasonString();
    return cobalt_reason;
  };

  // Looping to uint8_t::max() over an exhaustive switch ensures that adding a new
  // FinalShutdownReason requires adding a corresponding test case.
  for (uint32_t i = 0; i <= static_cast<uint32_t>(std::numeric_limits<std::uint8_t>::max()); ++i) {
    const auto reason = static_cast<FinalShutdownReason>(i);
    switch (reason) {
      case FinalShutdownReason::kNotParseable:
      case FinalShutdownReason::kBrownout:
      case FinalShutdownReason::kHwWatchdog:
      case FinalShutdownReason::kUserHardReset:
      case FinalShutdownReason::kSpontaneousReboot:
      case FinalShutdownReason::kKernelPanic:
      case FinalShutdownReason::kSwWatchdog:
      case FinalShutdownReason::kRootJobTermination: {
        const cobalt::LastRebootReason cobalt_reason = extract_unique_cobalt_reason(reason);
        EXPECT_TRUE(ungraceful_cobalt_reasons.contains(cobalt_reason))
            << "Missing ungraceful test case for "
            << FinalShutdownInfo(reason).ToRebootReasonString();
        break;
      }
      case FinalShutdownReason::kOom: {
        const cobalt::LastRebootReason cobalt_reason = extract_unique_cobalt_reason(reason);
        EXPECT_TRUE(ungraceful_cobalt_reasons.contains(cobalt_reason))
            << "Missing ungraceful test case for "
            << FinalShutdownInfo(reason).ToRebootReasonString();
        EXPECT_TRUE(graceful_crash_cobalt_reasons.contains(cobalt_reason))
            << "Missing graceful crash test case for "
            << FinalShutdownInfo(reason).ToRebootReasonString();
        break;
      }
      case FinalShutdownReason::kUserRequest:
      case FinalShutdownReason::kSystemUpdate:
      case FinalShutdownReason::kFdr:
      case FinalShutdownReason::kZbiSwap:
      case FinalShutdownReason::kNetstackMigration:
      case FinalShutdownReason::kAndroidNoReason:
      case FinalShutdownReason::kDeveloperRequest:
      case FinalShutdownReason::kBatteryDrained: {
        const cobalt::LastRebootReason cobalt_reason = extract_unique_cobalt_reason(reason);
        EXPECT_TRUE(graceful_no_crash_cobalt_reasons.contains(cobalt_reason))
            << "Missing graceful test case for "
            << FinalShutdownInfo(reason).ToRebootReasonString();
        break;
      }
      case FinalShutdownReason::kGenericGraceful:
      case FinalShutdownReason::kUnexpectedReasonGraceful:
      case FinalShutdownReason::kRetrySystemUpdate:
      case FinalShutdownReason::kHighTemperature:
      case FinalShutdownReason::kSessionFailure:
      case FinalShutdownReason::kSysmgrFailure:
      case FinalShutdownReason::kCriticalComponentFailure:
      case FinalShutdownReason::kAndroidUnexpectedReason:
      case FinalShutdownReason::kAndroidRescueParty:
      case FinalShutdownReason::kAndroidCriticalProcessFailure:
      case FinalShutdownReason::kUserRequestDeviceStuck:
      case FinalShutdownReason::kSuspensionFailure:
      case FinalShutdownReason::kCriticalDriverFailure:
      case FinalShutdownReason::kPowerLevelTransitionStuck: {
        const cobalt::LastRebootReason cobalt_reason = extract_unique_cobalt_reason(reason);
        EXPECT_TRUE(graceful_crash_cobalt_reasons.contains(cobalt_reason))
            << "Missing graceful crash test case for "
            << FinalShutdownInfo(reason).ToRebootReasonString();
        break;
      }
      case FinalShutdownReason::kCold:
      case FinalShutdownReason::kSpontaneousRebootDuringShutdown: {
        const cobalt::LastRebootReason cobalt_reason = extract_unique_cobalt_reason(reason);

        // Covered directly in GenericReporterTest because these do not fit the standard
        // parameterized setups. kCold files no crash report, and kSpontaneousRebootDuringShutdown
        // combines an ungraceful Zircon log with graceful shutdown state or FDR.
        EXPECT_FALSE(ungraceful_cobalt_reasons.contains(cobalt_reason));
        EXPECT_FALSE(graceful_no_crash_cobalt_reasons.contains(cobalt_reason));
        EXPECT_FALSE(graceful_crash_cobalt_reasons.contains(cobalt_reason));
        break;
      }
    }
  }
}

TEST(ReporterReasonCoverageTest, AllGracefulShutdownReasonsTested) {
  std::unordered_set<GracefulShutdownReason> tested_reasons;
  for (const GracefulShutdownTestParam& param : GracefulShutdownTestCases()) {
    if (param.graceful_shutdown_reasons.size() == 1) {
      tested_reasons.insert(param.graceful_shutdown_reasons[0]);
    }
  }
  for (const GracefulShutdownWithCrashTestParam& param : GracefulShutdownWithCrashTestCases()) {
    if (param.graceful_shutdown_reasons.size() == 1) {
      tested_reasons.insert(param.graceful_shutdown_reasons[0]);
    }
  }

  // Looping to uint8_t::max() over an exhaustive switch ensures that adding a new
  // GracefulShutdownReason requires adding a single-reason case to either GracefulReporterTest or
  // GracefulWithCrashReporterTest.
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
}  // namespace last_reboot
}  // namespace forensics
