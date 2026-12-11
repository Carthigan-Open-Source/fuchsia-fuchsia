// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/feedback/previous_boot_logs/previous_boot_logs_factory.h"

#include <memory>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/developer/forensics/feedback/attachments/provider.h"
#include "src/developer/forensics/feedback/config.h"
#include "src/developer/forensics/feedback_data/constants.h"
#include "src/developer/forensics/testing/unit_test_fixture.h"
#include "src/developer/forensics/utils/storage_size.h"
#include "src/lib/timekeeper/test_clock.h"

namespace forensics::feedback {
namespace {

using ::testing::UnorderedElementsAre;

using PreviousBootLogsFactoryTest = UnitTestFixture;

TEST_F(PreviousBootLogsFactoryTest, MatchesMaxPreviousBoots) {
  timekeeper::TestClock clock;
  const std::unique_ptr<AttachmentProvider> single =
      MakePreviousBootLogs(dispatcher(), &clock,
                           PersistedLogsConfig{
                               .total_size = StorageSize::Kilobytes(512),
                               .max_previous_boots = 1,
                           });
  EXPECT_THAT(single->GetKeys(), UnorderedElementsAre(feedback_data::kAttachmentLogSystemPrevious));

  const std::unique_ptr<AttachmentProvider> multiple =
      MakePreviousBootLogs(dispatcher(), &clock,
                           PersistedLogsConfig{
                               .total_size = StorageSize::Kilobytes(512),
                               .max_previous_boots = 2,
                           });
  EXPECT_THAT(multiple->GetKeys(),
              UnorderedElementsAre(feedback_data::kAttachmentLogSystemPrevious,
                                   "log.system.previous_boot_2.txt",
                                   feedback_data::kAttachmentAnnotationsPreviousBoot,
                                   "annotations.previous_boot_2.json"));
}

}  // namespace
}  // namespace forensics::feedback
