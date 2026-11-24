// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/feedback/previous_boot_logs/single_previous_boot_logs.h"

#include <lib/async/cpp/executor.h>

#include "src/developer/forensics/feedback/attachments/types.h"
#include "src/developer/forensics/feedback_data/constants.h"
#include "src/developer/forensics/testing/gpretty_printers.h"  // IWYU pragma: keep
#include "src/developer/forensics/testing/unit_test_fixture.h"
#include "src/developer/forensics/utils/errors.h"
#include "src/lib/files/file.h"
#include "src/lib/files/scoped_temp_dir.h"
#include "src/lib/timekeeper/async_test_clock.h"
#include "src/lib/timekeeper/clock.h"
#include "src/lib/timekeeper/test_clock.h"

namespace forensics::feedback {
namespace {

class SinglePreviousBootLogsTest : public UnitTestFixture {
 public:
  SinglePreviousBootLogsTest() : executor_(dispatcher()), clock_(dispatcher()) {}

 protected:
  async::Executor& GetExecutor() { return executor_; }

  timekeeper::Clock* Clock() { return &clock_; }

  std::string NewFile() {
    std::string path;
    dir_.NewTempFile(&path);
    return path;
  }

  std::string NewFile(const std::string& data) {
    std::string path;
    dir_.NewTempFileWithData(data, &path);
    return path;
  }

 private:
  async::Executor executor_;
  timekeeper::AsyncTestClock clock_;

  files::ScopedTempDir dir_;
};

TEST_F(SinglePreviousBootLogsTest, CheckKeys) {
  SinglePreviousBootLogs previous_boot_log(dispatcher(), Clock(),
                                           /*delete_previous_boot_log_at=*/std::nullopt,
                                           "/unused/path");
  EXPECT_EQ(previous_boot_log.GetKeys(),
            AttachmentKeys{feedback_data::kAttachmentLogSystemPrevious});
}

TEST_F(SinglePreviousBootLogsTest, PreviousBootLogDeletedAfterDeviceUptimeThresholdReached) {
  const uint64_t kTicket = 21;
  const std::string path = NewFile();

  // Check that the file exists
  EXPECT_TRUE(files::IsFile(path));

  SinglePreviousBootLogs previous_boot_log_(dispatcher(), Clock(), zx::sec(5), path);
  EXPECT_TRUE(files::IsFile(path));

  RunLoopFor(zx::sec(5));

  bool called = false;
  GetExecutor().schedule_task(previous_boot_log_.Get(kTicket)
                                  .and_then([&called](const AttachmentDataMap& result) {
                                    called = true;
                                    const AttachmentData& data =
                                        result.at(feedback_data::kAttachmentLogSystemPrevious);
                                    ASSERT_TRUE(data.HasError());
                                    EXPECT_EQ(data.Error(), Error::kCustom);
                                  })
                                  .or_else([] { FX_LOGS(FATAL) << "Logic error"; }));
  RunLoopUntilIdle();
  EXPECT_TRUE(called);

  // Check that the file is deleted after 5 seconds.
  EXPECT_FALSE(files::IsFile(path));
}

TEST_F(SinglePreviousBootLogsTest, ForceCompletionCalledWhenPromiseIsIncomplete) {
  const std::string path = NewFile();
  const uint64_t kTicket = 21;

  SinglePreviousBootLogs previous_boot_log_(dispatcher(), Clock(), zx::sec(5), path);

  AttachmentData attachment(Error::kNotSet);
  GetExecutor().schedule_task(previous_boot_log_.Get(kTicket)
                                  .and_then([&attachment](AttachmentDataMap& res) {
                                    attachment = std::move(
                                        res.at(feedback_data::kAttachmentLogSystemPrevious));
                                  })
                                  .or_else([] { FX_LOGS(FATAL) << "Logic error"; }));

  previous_boot_log_.ForceCompletion(kTicket, Error::kDefault);

  EXPECT_TRUE(files::IsFile(path));
}

TEST_F(SinglePreviousBootLogsTest, NoPreviousBootLog) {
  // Create a file even though we're testing what happens when SinglePreviousBootLogs thinks
  // there's no file. This will let us ensure SinglePreviousBootLogs doesn't attempt to delete the
  // file.
  const std::string path = NewFile();
  const uint64_t kTicket = 21;

  EXPECT_TRUE(files::IsFile(path));

  SinglePreviousBootLogs previous_boot_log_(dispatcher(), Clock(),
                                            /*delete_previous_boot_log_at=*/std::nullopt, path);
  GetExecutor().schedule_task(previous_boot_log_.Get(kTicket)
                                  .and_then([](const AttachmentDataMap& result) {
                                    const AttachmentData& data =
                                        result.at(feedback_data::kAttachmentLogSystemPrevious);
                                    ASSERT_TRUE(data.HasError());
                                    EXPECT_EQ(data.Error(), Error::kMissingValue);
                                  })
                                  .or_else([] { FX_LOGS(FATAL) << "Logic error"; }));

  // Arbitrarily run for 25 hours.
  RunLoopFor(zx::hour(25));

  EXPECT_TRUE(files::IsFile(path));
}

TEST_F(SinglePreviousBootLogsTest, LazilyDeleted) {
  const uint64_t kTicket = 21;
  const std::string path = NewFile();
  files::WriteFile(path, "test data");

  timekeeper::TestClock clock;
  SinglePreviousBootLogs previous_boot_log_(dispatcher(), &clock, zx::sec(5), path);
  EXPECT_TRUE(files::IsFile(path));

  std::optional<AttachmentData> result = std::nullopt;
  GetExecutor().schedule_task(
      previous_boot_log_.Get(kTicket)
          .and_then([&result](AttachmentDataMap& promise_result) mutable {
            result = std::move(promise_result.at(feedback_data::kAttachmentLogSystemPrevious));
          })
          .or_else([] { FX_LOGS(FATAL) << "Logic error"; }));
  RunLoopUntilIdle();

  ASSERT_TRUE(result.has_value());
  ASSERT_TRUE(result->HasValue());
  EXPECT_TRUE(files::IsFile(path));

  clock.SetBoot(clock.BootNow() + zx::sec(5));
  result = std::nullopt;
  GetExecutor().schedule_task(
      previous_boot_log_.Get(kTicket)
          .and_then([&result](AttachmentDataMap& promise_result) {
            result = std::move(promise_result.at(feedback_data::kAttachmentLogSystemPrevious));
          })
          .or_else([] { FX_LOGS(FATAL) << "Logic error"; }));
  RunLoopUntilIdle();

  ASSERT_TRUE(result.has_value());
  ASSERT_TRUE(result->HasError());
  EXPECT_EQ(result->Error(), Error::kCustom);

  // Check that the file is deleted after 5 seconds.
  EXPECT_FALSE(files::IsFile(path));
}

}  // namespace
}  // namespace forensics::feedback
