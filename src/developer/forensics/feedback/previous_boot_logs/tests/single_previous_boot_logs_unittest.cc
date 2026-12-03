// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/feedback/previous_boot_logs/single_previous_boot_logs.h"

#include <lib/async/cpp/executor.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/zx/time.h>

#include <cstdint>
#include <optional>
#include <string>
#include <utility>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/developer/forensics/feedback/attachments/types.h"
#include "src/developer/forensics/feedback_data/constants.h"
#include "src/developer/forensics/testing/gmatchers.h"
#include "src/developer/forensics/testing/gpretty_printers.h"  // IWYU pragma: keep
#include "src/developer/forensics/testing/unit_test_fixture.h"
#include "src/developer/forensics/utils/errors.h"
#include "src/lib/files/file.h"
#include "src/lib/files/path.h"
#include "src/lib/files/scoped_temp_dir.h"
#include "src/lib/timekeeper/async_test_clock.h"
#include "src/lib/timekeeper/clock.h"
#include "src/lib/timekeeper/test_clock.h"

namespace forensics::feedback {
namespace {

using ::testing::Optional;

constexpr char kPreviousBootLog[] = "previous boot log";

class SinglePreviousBootLogsTest : public UnitTestFixture {
 public:
  SinglePreviousBootLogsTest() : executor_(dispatcher()), clock_(dispatcher()) {}

 protected:
  async::Executor& GetExecutor() { return executor_; }

  timekeeper::Clock* Clock() { return &clock_; }

  std::string LogPath() {
    return files::JoinPath(temp_dir_.path(), "log.system.previous_boot.txt");
  }

  std::optional<AttachmentData> Collect(SinglePreviousBootLogs& provider) {
    std::optional<AttachmentData> data;
    executor_.schedule_task(provider.Get(/*ticket=*/1)
                                .and_then([&data](AttachmentDataMap& result) {
                                  data = std::move(
                                      result.at(feedback_data::kAttachmentLogSystemPrevious));
                                })
                                .or_else([] { FX_LOGS(FATAL) << "Logic error"; }));
    RunLoopUntilIdle();
    return data;
  }

 private:
  async::Executor executor_;
  timekeeper::AsyncTestClock clock_;
  files::ScopedTempDir temp_dir_;
};

TEST_F(SinglePreviousBootLogsTest, CheckKeys) {
  SinglePreviousBootLogs previous_boot_logs(dispatcher(), Clock(), zx::hour(24), "/unused/path",
                                            /*utc_boot_difference=*/std::nullopt);
  EXPECT_EQ(previous_boot_logs.GetKeys(),
            AttachmentKeys{feedback_data::kAttachmentLogSystemPrevious});
}

TEST_F(SinglePreviousBootLogsTest, CollectsPreviousBootLog) {
  const std::string path = LogPath();
  ASSERT_TRUE(files::WriteFile(path, kPreviousBootLog));

  SinglePreviousBootLogs previous_boot_logs(dispatcher(), Clock(), zx::hour(24), path,
                                            /*utc_boot_difference=*/std::nullopt);

  const std::optional<AttachmentData> data = Collect(previous_boot_logs);
  ASSERT_THAT(data, Optional(AttachmentDataIs(kPreviousBootLog)));
  EXPECT_EQ(data->Metadata(), AttachmentMetadata{});
}

TEST_F(SinglePreviousBootLogsTest, DeletesPreviousBootLogAfterMaxAge) {
  const std::string path = LogPath();
  ASSERT_TRUE(files::WriteFile(path, kPreviousBootLog));

  SinglePreviousBootLogs previous_boot_logs(dispatcher(), Clock(), zx::hour(2), path,
                                            /*utc_boot_difference=*/std::nullopt);

  RunLoopFor(zx::hour(1));
  EXPECT_TRUE(files::IsFile(path));

  RunLoopFor(zx::hour(1));
  EXPECT_FALSE(files::IsFile(path));

  EXPECT_THAT(Collect(previous_boot_logs), Optional(AttachmentDataIs(Error::kCustom)));
}

TEST_F(SinglePreviousBootLogsTest, DeletesPreviousBootLogAfterComponentRestart) {
  const std::string path = LogPath();
  ASSERT_TRUE(files::WriteFile(path, kPreviousBootLog));

  // Simulate component restart after suspend: boot uptime is 20h (4h remaining until 24h expiry),
  // while monotonic runtime is only 2h.
  timekeeper::TestClock clock;
  clock.SetBoot(zx::time_boot(0) + zx::hour(20));
  clock.SetMonotonic(zx::time_monotonic(0) + zx::hour(2));

  SinglePreviousBootLogs previous_boot_logs(dispatcher(), &clock, zx::hour(24), path,
                                            /*utc_boot_difference=*/std::nullopt);

  RunLoopFor(zx::hour(3));
  EXPECT_TRUE(files::IsFile(path));

  RunLoopFor(zx::hour(1));
  EXPECT_FALSE(files::IsFile(path));
  EXPECT_THAT(Collect(previous_boot_logs), Optional(AttachmentDataIs(Error::kCustom)));
}

TEST_F(SinglePreviousBootLogsTest, DeletesAlreadyExpiredPreviousBootLogAtConstruction) {
  const std::string path = LogPath();
  ASSERT_TRUE(files::WriteFile(path, kPreviousBootLog));

  // Simulate component restart after suspend where boot uptime has already passed max age even
  // though monotonic runtime has not.
  timekeeper::TestClock clock;
  clock.SetBoot(zx::time_boot(0) + zx::hour(25));
  clock.SetMonotonic(zx::time_monotonic(0) + zx::hour(1));

  SinglePreviousBootLogs previous_boot_logs(dispatcher(), &clock, zx::hour(24), path,
                                            /*utc_boot_difference=*/std::nullopt);
  EXPECT_FALSE(files::IsFile(path));

  EXPECT_THAT(Collect(previous_boot_logs), Optional(AttachmentDataIs(Error::kCustom)));
}

TEST_F(SinglePreviousBootLogsTest, DoesNotDeleteAfterDestruction) {
  const std::string path = LogPath();
  ASSERT_TRUE(files::WriteFile(path, kPreviousBootLog));

  {
    SinglePreviousBootLogs previous_boot_logs(dispatcher(), Clock(), zx::hour(2), path,
                                              /*utc_boot_difference=*/std::nullopt);
    EXPECT_TRUE(files::IsFile(path));
  }

  RunLoopFor(zx::hour(2));
  EXPECT_TRUE(files::IsFile(path));
}

TEST_F(SinglePreviousBootLogsTest, LazilyDeletesPreviousBootLogAfterMaxAge) {
  const std::string path = LogPath();
  ASSERT_TRUE(files::WriteFile(path, kPreviousBootLog));

  timekeeper::TestClock clock;
  clock.SetBoot(zx::time_boot(0));
  SinglePreviousBootLogs previous_boot_logs(dispatcher(), &clock, zx::sec(5), path,
                                            /*utc_boot_difference=*/std::nullopt);
  EXPECT_TRUE(files::IsFile(path));

  EXPECT_THAT(Collect(previous_boot_logs), Optional(AttachmentDataIs(kPreviousBootLog)));
  EXPECT_TRUE(files::IsFile(path));

  clock.SetBoot(zx::time_boot(0) + zx::sec(5));
  EXPECT_THAT(Collect(previous_boot_logs), Optional(AttachmentDataIs(Error::kCustom)));
  EXPECT_FALSE(files::IsFile(path));

  // Recreate the file and advance past the delayed task to verify the task becomes a no-op once the
  // file has already been lazily deleted.
  ASSERT_TRUE(files::WriteFile(path, kPreviousBootLog));
  RunLoopFor(zx::sec(5));
  EXPECT_TRUE(files::IsFile(path));
}

TEST_F(SinglePreviousBootLogsTest, NoPreviousBootLog) {
  const std::string path = LogPath();
  ASSERT_FALSE(files::IsFile(path));

  SinglePreviousBootLogs previous_boot_logs(dispatcher(), Clock(), zx::hour(24), path,
                                            /*utc_boot_difference=*/std::nullopt);

  EXPECT_THAT(Collect(previous_boot_logs), Optional(AttachmentDataIs(Error::kFileReadFailure)));

  // Create a file afterwards to verify no proactive deletion task was scheduled when the file did
  // not exist at construction.
  ASSERT_TRUE(files::WriteFile(path, kPreviousBootLog));

  RunLoopFor(zx::hour(25));
  EXPECT_TRUE(files::IsFile(path));
}

TEST_F(SinglePreviousBootLogsTest, ForceCompletionCalledWhenPromiseIsIncomplete) {
  const std::string path = LogPath();
  ASSERT_TRUE(files::WriteFile(path, kPreviousBootLog));

  SinglePreviousBootLogs previous_boot_logs(dispatcher(), Clock(), zx::sec(5), path,
                                            /*utc_boot_difference=*/std::nullopt);

  // Schedule Get() directly instead of calling Collect(), which runs the loop before
  // ForceCompletion() can be called.
  constexpr uint64_t kTicket = 21;
  std::optional<AttachmentData> data;
  GetExecutor().schedule_task(previous_boot_logs.Get(kTicket)
                                  .and_then([&data](AttachmentDataMap& result) {
                                    data = std::move(
                                        result.at(feedback_data::kAttachmentLogSystemPrevious));
                                  })
                                  .or_else([] { FX_LOGS(FATAL) << "Logic error"; }));

  previous_boot_logs.ForceCompletion(kTicket, Error::kDefault);
  RunLoopUntilIdle();

  EXPECT_THAT(data, Optional(AttachmentDataIs(kPreviousBootLog)));
  EXPECT_TRUE(files::IsFile(path));
}

TEST_F(SinglePreviousBootLogsTest, AddsUtcBootDifferenceToLogMetadata) {
  const std::string path = LogPath();
  ASSERT_TRUE(files::WriteFile(path, kPreviousBootLog));

  SinglePreviousBootLogs previous_boot_logs(dispatcher(), Clock(), zx::hour(24), path,
                                            /*utc_boot_difference=*/zx::nsec(100));

  const std::optional<AttachmentData> data = Collect(previous_boot_logs);
  ASSERT_THAT(data, Optional(AttachmentDataIs(kPreviousBootLog)));
  EXPECT_EQ(data->Metadata(), AttachmentMetadata{.utc_boot_difference = zx::nsec(100)});
}

TEST_F(SinglePreviousBootLogsTest, OmitsUtcBootDifferenceWhenFileMissing) {
  const std::string path = LogPath();

  SinglePreviousBootLogs previous_boot_logs(dispatcher(), Clock(), zx::hour(24), path,
                                            /*utc_boot_difference=*/zx::nsec(100));

  const std::optional<AttachmentData> data = Collect(previous_boot_logs);
  ASSERT_THAT(data, Optional(AttachmentDataIs(Error::kFileReadFailure)));
  EXPECT_EQ(data->Metadata(), AttachmentMetadata{});
}

}  // namespace
}  // namespace forensics::feedback
