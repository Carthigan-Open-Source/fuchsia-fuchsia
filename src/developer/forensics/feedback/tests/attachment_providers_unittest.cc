// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/feedback/attachment_providers.h"

#include <lib/async/cpp/executor.h>
#include <lib/inspect/cpp/vmo/types.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/zx/job.h>
#include <lib/zx/time.h>

#include <cstddef>
#include <memory>
#include <set>
#include <string>
#include <utility>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/developer/forensics/feedback/attachments/types.h"
#include "src/developer/forensics/feedback/previous_boot_logs/multi_previous_boot_logs.h"
#include "src/developer/forensics/feedback_data/constants.h"
#include "src/developer/forensics/feedback_data/inspect_data_budget.h"
#include "src/developer/forensics/testing/gmatchers.h"
#include "src/developer/forensics/testing/gpretty_printers.h"  // IWYU pragma: keep
#include "src/developer/forensics/testing/unit_test_fixture.h"
#include "src/developer/forensics/utils/cobalt/logger.h"
#include "src/developer/forensics/utils/errors.h"
#include "src/developer/forensics/utils/inspect_node_manager.h"
#include "src/developer/forensics/utils/redact/redactor.h"
#include "src/developer/forensics/utils/storage_size.h"
#include "src/lib/files/scoped_temp_dir.h"
#include "src/lib/timekeeper/test_clock.h"

namespace forensics::feedback {
namespace {

using ::testing::Pair;
using ::testing::UnorderedElementsAre;

class AttachmentProvidersTest : public UnitTestFixture {
 public:
  AttachmentProvidersTest()
      : executor_(dispatcher()),
        cobalt_(dispatcher(), services(), &clock_),
        redactor_(inspect::BoolProperty{}),
        inspect_node_manager_(&InspectRoot()),
        inspect_data_budget_(/*limit_data=*/false, &inspect_node_manager_, &cobalt_) {}

 protected:
  AttachmentProviders MakeProviders(const size_t max_previous_boots,
                                    std::set<std::string> allowlist) {
    auto previous_boot_logs = std::make_unique<MultiPreviousBootLogs>(
        dispatcher(), &clock_, /*persisted_logs_total_size=*/StorageSize::Kilobytes(512),
        max_previous_boots, /*max_previous_boot_age_uptime=*/zx::hour(24), temp_dir_.path());
    return AttachmentProviders(dispatcher(), services(), /*system_log_recorder_services=*/nullptr,
                               std::move(previous_boot_logs), &clock_, &redactor_,
                               &inspect_data_budget_, std::move(allowlist), &cobalt_, zx::job());
  }

  Attachments Collect(AttachmentProviders& providers) {
    Attachments attachments;
    bool completed = false;
    executor_.schedule_task(providers.GetAttachmentManager()
                                ->GetAttachments(zx::duration::infinite())
                                .and_then([&attachments, &completed](Attachments& result) {
                                  attachments = std::move(result);
                                  completed = true;
                                })
                                .or_else([] { FX_LOGS(FATAL) << "Unreachable branch"; }));
    RunLoopUntilIdle();
    FX_CHECK(completed);
    return attachments;
  }

 private:
  async::Executor executor_;
  timekeeper::TestClock clock_;
  cobalt::Logger cobalt_;
  IdentityRedactor redactor_;
  InspectNodeManager inspect_node_manager_;
  feedback_data::InspectDataBudget inspect_data_budget_;
  files::ScopedTempDir temp_dir_;
};

TEST_F(AttachmentProvidersTest, ExpandsAllowlistWhenPreviousBootLogsAllowlisted) {
  AttachmentProviders providers =
      MakeProviders(/*max_previous_boots=*/2, {feedback_data::kAttachmentLogSystemPrevious});

  EXPECT_THAT(providers.Allowlist(),
              UnorderedElementsAre(feedback_data::kAttachmentLogSystemPrevious,
                                   "log.system.previous_boot_2.txt",
                                   feedback_data::kAttachmentAnnotationsPreviousBoot,
                                   "annotations.previous_boot_2.json"));

  EXPECT_THAT(
      Collect(providers),
      UnorderedElementsAre(
          Pair(feedback_data::kAttachmentLogSystemPrevious,
               AttachmentValueIs(Error::kMissingValue)),
          Pair("log.system.previous_boot_2.txt", AttachmentValueIs(Error::kMissingValue)),
          Pair(feedback_data::kAttachmentAnnotationsPreviousBoot,
               AttachmentValueIs(Error::kMissingValue)),
          Pair("annotations.previous_boot_2.json", AttachmentValueIs(Error::kMissingValue))));
}

TEST_F(AttachmentProvidersTest, PreservesOtherAllowlistedKeysWhenExpanding) {
  AttachmentProviders providers = MakeProviders(
      /*max_previous_boots=*/2,
      {feedback_data::kAttachmentLogSystemPrevious, feedback_data::kAttachmentProcessTree});

  EXPECT_THAT(providers.Allowlist(),
              UnorderedElementsAre(
                  feedback_data::kAttachmentLogSystemPrevious, "log.system.previous_boot_2.txt",
                  feedback_data::kAttachmentAnnotationsPreviousBoot,
                  "annotations.previous_boot_2.json", feedback_data::kAttachmentProcessTree));

  EXPECT_THAT(
      Collect(providers),
      UnorderedElementsAre(
          Pair(feedback_data::kAttachmentLogSystemPrevious,
               AttachmentValueIs(Error::kMissingValue)),
          Pair("log.system.previous_boot_2.txt", AttachmentValueIs(Error::kMissingValue)),
          Pair(feedback_data::kAttachmentAnnotationsPreviousBoot,
               AttachmentValueIs(Error::kMissingValue)),
          Pair("annotations.previous_boot_2.json", AttachmentValueIs(Error::kMissingValue)),
          Pair(feedback_data::kAttachmentProcessTree, AttachmentValueIs(Error::kMissingValue))));
}

TEST_F(AttachmentProvidersTest, DoesNotExpandAllowlistWhenPreviousBootLogsNotAllowlisted) {
  AttachmentProviders providers =
      MakeProviders(/*max_previous_boots=*/2, {feedback_data::kAttachmentKernelBootOptions});

  EXPECT_THAT(providers.Allowlist(),
              UnorderedElementsAre(feedback_data::kAttachmentKernelBootOptions));
}

}  // namespace
}  // namespace forensics::feedback
