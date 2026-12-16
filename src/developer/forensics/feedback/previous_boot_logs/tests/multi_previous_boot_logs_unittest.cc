// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/feedback/previous_boot_logs/multi_previous_boot_logs.h"

#include <lib/async/cpp/executor.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/zx/time.h>

#include <cstddef>
#include <cstdint>
#include <optional>
#include <string>
#include <utility>
#include <vector>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/developer/forensics/feedback/attachments/types.h"
#include "src/developer/forensics/feedback/constants.h"
#include "src/developer/forensics/feedback/previous_boot_logs/boot_info.h"
#include "src/developer/forensics/feedback_data/constants.h"
#include "src/developer/forensics/feedback_data/system_log_recorder/encoding/production_encoding.h"
#include "src/developer/forensics/testing/gmatchers.h"
#include "src/developer/forensics/testing/gpretty_printers.h"  // IWYU pragma: keep
#include "src/developer/forensics/testing/unit_test_fixture.h"
#include "src/developer/forensics/utils/errors.h"
#include "src/developer/forensics/utils/storage_size.h"
#include "src/lib/files/directory.h"
#include "src/lib/files/file.h"
#include "src/lib/files/path.h"
#include "src/lib/files/scoped_temp_dir.h"
#include "src/lib/timekeeper/async_test_clock.h"
#include "src/lib/timekeeper/clock.h"
#include "src/lib/timekeeper/test_clock.h"

namespace forensics::feedback {
namespace {

using ::testing::Pair;
using ::testing::TestParamInfo;
using ::testing::UnorderedElementsAre;
using ::testing::ValuesIn;
using ::testing::WithParamInterface;

class MultiPreviousBootLogsTest : public UnitTestFixture {
 public:
  MultiPreviousBootLogsTest() : executor_(dispatcher()), clock_(dispatcher()) {}

 protected:
  async::Executor& GetExecutor() { return executor_; }

  timekeeper::Clock* Clock() { return &clock_; }

  std::string PreviousLogsDir() {
    return files::JoinPath(temp_dir_.path(), "previous_system_logs");
  }

  std::string SeqDir(const uint64_t seq) {
    return files::JoinPath(PreviousLogsDir(), std::to_string(seq));
  }

  MultiPreviousBootLogs CreateLogs(const size_t max_previous_boots = 5,
                                   const zx::duration max_previous_boot_age_uptime = zx::hour(24),
                                   timekeeper::Clock* clock = nullptr) {
    return MultiPreviousBootLogs(dispatcher(), clock != nullptr ? clock : &clock_,
                                 /*persisted_logs_total_size=*/StorageSize::Kilobytes(512),
                                 max_previous_boots, max_previous_boot_age_uptime,
                                 PreviousLogsDir());
  }

  AttachmentDataMap Collect(MultiPreviousBootLogs& previous_boot_logs) {
    AttachmentDataMap result;
    bool completed = false;
    executor_.schedule_task(previous_boot_logs.Get(/*ticket=*/1)
                                .and_then([&result, &completed](AttachmentDataMap& map) {
                                  result = std::move(map);
                                  completed = true;
                                })
                                .or_else([] { FX_LOGS(FATAL) << "Logic error"; }));
    RunLoopUntilIdle();
    FX_CHECK(completed);
    return result;
  }

  void WriteBoot(const uint64_t seq, const std::optional<zx::duration> uptime,
                 const bool write_log_file = true) {
    const std::string dir = SeqDir(seq);
    ASSERT_TRUE(files::CreateDirectory(dir));
    if (write_log_file) {
      ASSERT_TRUE(files::WriteFile(files::JoinPath(dir, "0"), "compressed_log"));
    }
    ASSERT_TRUE(files::WriteFile(files::JoinPath(dir, kBootInfoFilename),
                                 BootInfo{.uptime = uptime}.ToJson()));
  }

  void WriteBootWithoutBootInfo(const uint64_t seq) {
    const std::string dir = SeqDir(seq);
    ASSERT_TRUE(files::CreateDirectory(dir));
    ASSERT_TRUE(files::WriteFile(files::JoinPath(dir, "0"), "compressed_log"));
  }

  void WriteEncodedBoot(const uint64_t seq, const std::optional<std::string>& log_message,
                        const std::optional<std::string>& annotations_json, const BootInfo& info) {
    const std::string dir = SeqDir(seq);
    ASSERT_TRUE(files::CreateDirectory(dir));
    if (log_message.has_value()) {
      feedback_data::system_log_recorder::ProductionEncoder encoder;
      ASSERT_TRUE(files::WriteFile(files::JoinPath(dir, "0"), encoder.Encode(*log_message)));
    }
    if (annotations_json.has_value()) {
      ASSERT_TRUE(files::WriteFile(files::JoinPath(dir, feedback_data::kAttachmentAnnotations),
                                   *annotations_json));
    }
    ASSERT_TRUE(files::WriteFile(files::JoinPath(dir, kBootInfoFilename), info.ToJson()));
  }

 private:
  async::Executor executor_;
  timekeeper::AsyncTestClock clock_;
  files::ScopedTempDir temp_dir_;
};

TEST_F(MultiPreviousBootLogsTest, GetKeysReturnsLogAndAnnotationKeys) {
  const MultiPreviousBootLogs previous_boot_logs = CreateLogs(/*max_previous_boots=*/3);
  EXPECT_THAT(
      previous_boot_logs.GetKeys(),
      UnorderedElementsAre(feedback_data::kAttachmentLogSystemPrevious,
                           "log.system.previous_boot_2.txt", "log.system.previous_boot_3.txt",
                           feedback_data::kAttachmentAnnotationsPreviousBoot,
                           "annotations.previous_boot_2.json", "annotations.previous_boot_3.json"));
}

TEST_F(MultiPreviousBootLogsTest, ReturnsLogsAndAnnotationsNewestFirst) {
  const std::string kBoot1Annotations = R"({"system.boot-id.current": "boot-1"})";
  const std::string kBoot2Annotations = R"({"system.boot-id.current": "boot-2"})";

  WriteEncodedBoot(/*seq=*/0, "Log from boot 1", kBoot1Annotations,
                   BootInfo{.uptime = zx::hour(1)});
  WriteEncodedBoot(/*seq=*/1, "Log from boot 2", kBoot2Annotations,
                   BootInfo{.uptime = zx::hour(2)});

  MultiPreviousBootLogs previous_boot_logs = CreateLogs(/*max_previous_boots=*/2);

  // Index 1 is the newest previous boot (boot 2); index 2 is the second newest (boot 1).
  EXPECT_THAT(
      Collect(previous_boot_logs),
      UnorderedElementsAre(
          Pair(feedback_data::kAttachmentLogSystemPrevious, AttachmentDataIs("Log from boot 2")),
          Pair("log.system.previous_boot_2.txt", AttachmentDataIs("Log from boot 1")),
          Pair(feedback_data::kAttachmentAnnotationsPreviousBoot,
               AttachmentDataIs(kBoot2Annotations)),
          Pair("annotations.previous_boot_2.json", AttachmentDataIs(kBoot1Annotations))));
}

TEST_F(MultiPreviousBootLogsTest, ReturnsMissingValueForUnusedBootSlots) {
  const std::string kBoot1Annotations = R"({"system.boot-id.current": "boot-1"})";
  WriteEncodedBoot(/*seq=*/0, "Log from boot 1", kBoot1Annotations,
                   BootInfo{.uptime = zx::hour(1)});

  MultiPreviousBootLogs previous_boot_logs = CreateLogs(/*max_previous_boots=*/2);
  EXPECT_THAT(
      Collect(previous_boot_logs),
      UnorderedElementsAre(
          Pair(feedback_data::kAttachmentLogSystemPrevious, AttachmentDataIs("Log from boot 1")),
          Pair("log.system.previous_boot_2.txt", AttachmentDataIs(Error::kMissingValue)),
          Pair(feedback_data::kAttachmentAnnotationsPreviousBoot,
               AttachmentDataIs(kBoot1Annotations)),
          Pair("annotations.previous_boot_2.json", AttachmentDataIs(Error::kMissingValue))));
}

TEST_F(MultiPreviousBootLogsTest, PopulatesLogMetadataFromBootInfo) {
  const std::string kBoot1Annotations = R"({"system.boot-id.current": "boot-1"})";
  WriteEncodedBoot(/*seq=*/0, "Log from boot 1", kBoot1Annotations,
                   BootInfo{
                       .boot_id = "boot-1",
                       .uptime = zx::hour(1),
                       .utc_boot_difference = zx::sec(100),
                   });

  MultiPreviousBootLogs previous_boot_logs = CreateLogs(/*max_previous_boots=*/2);
  const AttachmentDataMap data = Collect(previous_boot_logs);
  EXPECT_EQ(data.at(feedback_data::kAttachmentLogSystemPrevious).Metadata(),
            (AttachmentMetadata{
                .utc_boot_difference = zx::sec(100),
                .boot_id = "boot-1",
            }));
  EXPECT_EQ(data.at("log.system.previous_boot_2.txt").Metadata(), AttachmentMetadata{});
  EXPECT_EQ(data.at(feedback_data::kAttachmentAnnotationsPreviousBoot).Metadata(),
            AttachmentMetadata{});
  EXPECT_EQ(data.at("annotations.previous_boot_2.json").Metadata(), AttachmentMetadata{});
}

TEST_F(MultiPreviousBootLogsTest, BootWithNoLogFilesInMiddleOfChainReturnsMissingValueForLog) {
  const std::string kBoot1Annotations = R"({"system.boot-id.current": "boot-1"})";
  const std::string kBoot2Annotations = R"({"system.boot-id.current": "boot-2"})";

  // Boot 0 (older) has log files.
  WriteEncodedBoot(/*seq=*/0, "Log from boot 1", kBoot1Annotations,
                   BootInfo{
                       .boot_id = "boot-1",
                       .uptime = zx::hour(1),
                       .utc_boot_difference = zx::sec(100),
                   });

  // Boot 1 (newer) has no numeric log files, only annotations.json and boot_info.json.
  WriteEncodedBoot(/*seq=*/1, /*log_message=*/std::nullopt, kBoot2Annotations,
                   BootInfo{
                       .boot_id = "boot-2",
                       .uptime = zx::hour(1),
                       .utc_boot_difference = zx::sec(200),
                   });

  MultiPreviousBootLogs previous_boot_logs = CreateLogs(/*max_previous_boots=*/2);
  const AttachmentDataMap data = Collect(previous_boot_logs);

  // Boot 1 (index 1) is kept so boot 0's age remains computable, but its log is missing.
  EXPECT_THAT(
      data,
      UnorderedElementsAre(
          Pair(feedback_data::kAttachmentLogSystemPrevious, AttachmentDataIs(Error::kMissingValue)),
          Pair("log.system.previous_boot_2.txt", AttachmentDataIs("Log from boot 1")),
          Pair(feedback_data::kAttachmentAnnotationsPreviousBoot,
               AttachmentDataIs(kBoot2Annotations)),
          Pair("annotations.previous_boot_2.json", AttachmentDataIs(kBoot1Annotations))));
}

TEST_F(MultiPreviousBootLogsTest, EmptyLogFileReturnsFileReadFailure) {
  const std::string boot_dir = SeqDir(0);
  ASSERT_TRUE(files::CreateDirectory(boot_dir));

  // A zero-byte log file causes Concatenate() to return ReaderError::kIoError.
  ASSERT_TRUE(files::WriteFile(files::JoinPath(boot_dir, "0"), ""));
  ASSERT_TRUE(files::WriteFile(files::JoinPath(boot_dir, kBootInfoFilename),
                               BootInfo{
                                   .boot_id = "boot-1",
                                   .uptime = zx::hour(1),
                                   .utc_boot_difference = std::nullopt,
                               }
                                   .ToJson()));

  MultiPreviousBootLogs previous_boot_logs = CreateLogs(/*max_previous_boots=*/2);
  const AttachmentDataMap data = Collect(previous_boot_logs);
  EXPECT_THAT(data.at(feedback_data::kAttachmentLogSystemPrevious),
              AttachmentDataIs(Error::kFileReadFailure));
}

TEST_F(MultiPreviousBootLogsTest, CorruptLogFileReturnsFileReadFailure) {
  const std::string boot_dir = SeqDir(0);
  ASSERT_TRUE(files::CreateDirectory(boot_dir));

  // A 2-byte zero chunk size (kEncodeSizeError) causes the LZ4 decoder to reset and produce an
  // empty decoded log, which Concatenate() treats as ReaderError::kDecompressionError.
  ASSERT_TRUE(files::WriteFile(files::JoinPath(boot_dir, "0"), std::string(2, '\0')));
  ASSERT_TRUE(files::WriteFile(files::JoinPath(boot_dir, kBootInfoFilename),
                               BootInfo{
                                   .boot_id = "boot-1",
                                   .uptime = zx::hour(1),
                                   .utc_boot_difference = std::nullopt,
                               }
                                   .ToJson()));

  MultiPreviousBootLogs previous_boot_logs = CreateLogs(/*max_previous_boots=*/2);
  const AttachmentDataMap data = Collect(previous_boot_logs);
  EXPECT_THAT(data.at(feedback_data::kAttachmentLogSystemPrevious),
              AttachmentDataIs(Error::kFileReadFailure));
}

TEST_F(MultiPreviousBootLogsTest, MissingAnnotationsFileReturnsMissingValue) {
  WriteEncodedBoot(/*seq=*/0, "Log from boot 1", /*annotations_json=*/std::nullopt,
                   BootInfo{
                       .boot_id = "boot-1",
                       .uptime = zx::hour(1),
                       .utc_boot_difference = std::nullopt,
                   });

  MultiPreviousBootLogs previous_boot_logs = CreateLogs(/*max_previous_boots=*/2);
  const AttachmentDataMap data = Collect(previous_boot_logs);
  EXPECT_THAT(data.at(feedback_data::kAttachmentLogSystemPrevious),
              AttachmentDataIs("Log from boot 1"));
  EXPECT_THAT(data.at(feedback_data::kAttachmentAnnotationsPreviousBoot),
              AttachmentDataIs(Error::kMissingValue));
}

TEST_F(MultiPreviousBootLogsTest, EmptyAnnotationsFileReturnsMissingValue) {
  WriteEncodedBoot(/*seq=*/0, "Log from boot 1", /*annotations_json=*/"",
                   BootInfo{
                       .boot_id = "boot-1",
                       .uptime = zx::hour(1),
                       .utc_boot_difference = std::nullopt,
                   });

  MultiPreviousBootLogs previous_boot_logs = CreateLogs(/*max_previous_boots=*/2);
  const AttachmentDataMap data = Collect(previous_boot_logs);
  EXPECT_THAT(data.at(feedback_data::kAttachmentAnnotationsPreviousBoot),
              AttachmentDataIs(Error::kMissingValue));
}

struct InvalidAnnotationsParam {
  std::string test_name;
  std::string content;
};

class MultiPreviousBootLogsInvalidAnnotationsTest
    : public MultiPreviousBootLogsTest,
      public WithParamInterface<InvalidAnnotationsParam> {};

INSTANTIATE_TEST_SUITE_P(WithInvalidJson, MultiPreviousBootLogsInvalidAnnotationsTest,
                         ValuesIn(std::vector<InvalidAnnotationsParam>({
                             {
                                 .test_name = "TornWrite",
                                 .content = R"({"system.boot-id.current": "boot-1")",
                             },
                             {
                                 .test_name = "MalformedSyntax",
                                 .content = "not json at all",
                             },
                             {
                                 .test_name = "JsonArrayInsteadOfObject",
                                 .content = R"(["not", "an", "object"])",
                             },
                             {
                                 .test_name = "JsonStringInsteadOfObject",
                                 .content = R"("just a string")",
                             },
                         })),
                         [](const TestParamInfo<InvalidAnnotationsParam>& info) {
                           return info.param.test_name;
                         });

TEST_P(MultiPreviousBootLogsInvalidAnnotationsTest, ReturnsBadValue) {
  const InvalidAnnotationsParam& params = GetParam();
  WriteEncodedBoot(/*seq=*/0, "Log from boot 1", params.content,
                   BootInfo{
                       .boot_id = "boot-1",
                       .uptime = zx::hour(1),
                       .utc_boot_difference = std::nullopt,
                   });

  MultiPreviousBootLogs previous_boot_logs = CreateLogs(/*max_previous_boots=*/2);
  const AttachmentDataMap data = Collect(previous_boot_logs);
  EXPECT_THAT(data.at(feedback_data::kAttachmentAnnotationsPreviousBoot),
              AttachmentDataIs(Error::kBadValue));
}

TEST_F(MultiPreviousBootLogsTest, ForceCompletionIsNoOp) {
  const std::string kBootAnnotations = R"({"system.boot-id.current": "boot-1"})";
  WriteEncodedBoot(/*seq=*/0, "Log from boot 1", kBootAnnotations,
                   BootInfo{
                       .boot_id = "boot-1",
                       .uptime = zx::hour(1),
                       .utc_boot_difference = std::nullopt,
                   });

  MultiPreviousBootLogs previous_boot_logs = CreateLogs(/*max_previous_boots=*/2);

  // Schedule Get() directly so ForceCompletion() runs before the loop polls the promise.
  constexpr uint64_t kTicket = 21;
  std::optional<AttachmentDataMap> data;
  GetExecutor().schedule_task(
      previous_boot_logs.Get(kTicket)
          .and_then([&data](AttachmentDataMap& map) { data = std::move(map); })
          .or_else([] { FX_LOGS(FATAL) << "Logic error"; }));

  previous_boot_logs.ForceCompletion(kTicket, Error::kTimeout);
  RunLoopUntilIdle();

  ASSERT_TRUE(data.has_value());
  EXPECT_THAT(data->at(feedback_data::kAttachmentLogSystemPrevious),
              AttachmentDataIs("Log from boot 1"));
  EXPECT_THAT(data->at(feedback_data::kAttachmentAnnotationsPreviousBoot),
              AttachmentDataIs(kBootAnnotations));
}

TEST_F(MultiPreviousBootLogsTest, BootWithNoLogsKeptInMiddleDeletedWhenOldest) {
  // Boot 0 has logs; Boot 1 has no log files (boot_info.json only, in the middle); Boot 2 has
  // logs.
  WriteBoot(/*seq=*/0, /*uptime=*/zx::hour(1), /*write_log_file=*/true);
  WriteBoot(/*seq=*/1, /*uptime=*/zx::hour(2), /*write_log_file=*/false);
  WriteBoot(/*seq=*/2, /*uptime=*/zx::hour(3), /*write_log_file=*/true);

  RunLoopFor(zx::hour(1));
  MultiPreviousBootLogs previous_boot_logs = CreateLogs();

  // Boot 1 is in the middle of the chain (Boot 0 is older and has logs), so Boot 1 is kept.
  EXPECT_TRUE(files::IsDirectory(SeqDir(0)));
  EXPECT_TRUE(files::IsDirectory(SeqDir(1)));
  EXPECT_TRUE(files::IsDirectory(SeqDir(2)));

  // Simulate system_log_recorder evicting Boot 0's only log file. Now neither Boot 0 nor Boot 1
  // has log files, so pruning deletes both Boot 0 and Boot 1 and stops at Boot 2.
  ASSERT_TRUE(files::DeletePath(files::JoinPath(SeqDir(0), "0"), /*recursive=*/false));
  Collect(previous_boot_logs);
  EXPECT_FALSE(files::IsDirectory(SeqDir(0)));
  EXPECT_FALSE(files::IsDirectory(SeqDir(1)));
  EXPECT_TRUE(files::IsDirectory(SeqDir(2)));
}

TEST_F(MultiPreviousBootLogsTest, MissingBootInfoDeletesBootAndOlderBoots) {
  WriteBoot(/*seq=*/0, /*uptime=*/zx::hour(1));

  // Simulate crash between rename and writing boot_info.json for boot 1.
  WriteBootWithoutBootInfo(/*seq=*/1);
  WriteBoot(/*seq=*/2, /*uptime=*/zx::hour(1));

  MultiPreviousBootLogs previous_boot_logs = CreateLogs();

  EXPECT_FALSE(files::IsDirectory(SeqDir(0)));
  EXPECT_FALSE(files::IsDirectory(SeqDir(1)));
  EXPECT_TRUE(files::IsDirectory(SeqDir(2)));
}

TEST_F(MultiPreviousBootLogsTest, CorruptBootInfoDeletesBootAndOlderBoots) {
  WriteBoot(/*seq=*/0, /*uptime=*/zx::hour(1));
  WriteBootWithoutBootInfo(/*seq=*/1);
  ASSERT_TRUE(files::WriteFile(files::JoinPath(SeqDir(1), kBootInfoFilename), "{corrupt json"));
  WriteBoot(/*seq=*/2, /*uptime=*/zx::hour(1));

  MultiPreviousBootLogs previous_boot_logs = CreateLogs();

  EXPECT_FALSE(files::IsDirectory(SeqDir(0)));
  EXPECT_FALSE(files::IsDirectory(SeqDir(1)));
  EXPECT_TRUE(files::IsDirectory(SeqDir(2)));
}

TEST_F(MultiPreviousBootLogsTest, PrunesByMaxPreviousBootsCount) {
  WriteBoot(/*seq=*/0, /*uptime=*/zx::hour(1));
  WriteBoot(/*seq=*/1, /*uptime=*/zx::hour(1));
  WriteBoot(/*seq=*/2, /*uptime=*/zx::hour(1));
  WriteBoot(/*seq=*/3, /*uptime=*/zx::hour(1));

  MultiPreviousBootLogs previous_boot_logs = CreateLogs(/*max_previous_boots=*/2);

  EXPECT_FALSE(files::IsDirectory(SeqDir(0)));
  EXPECT_FALSE(files::IsDirectory(SeqDir(1)));
  EXPECT_TRUE(files::IsDirectory(SeqDir(2)));
  EXPECT_TRUE(files::IsDirectory(SeqDir(3)));
}

TEST_F(MultiPreviousBootLogsTest, PrunesByCumulativeUptimeAge) {
  // Boot 0 (oldest): age = current_uptime (4h) + boot2 (10h) + boot1 (10h) = 24h -> expired.
  WriteBoot(/*seq=*/0, /*uptime=*/zx::hour(5));

  // Boot 1 (middle): age = current_uptime (4h) + boot2 (10h) = 14h < 24h -> kept.
  WriteBoot(/*seq=*/1, /*uptime=*/zx::hour(10));

  // Boot 2 (newest): age = current_uptime (4h) < 24h -> kept.
  WriteBoot(/*seq=*/2, /*uptime=*/zx::hour(10));

  RunLoopFor(zx::hour(4));
  MultiPreviousBootLogs previous_boot_logs = CreateLogs();

  EXPECT_FALSE(files::IsDirectory(SeqDir(0)));
  EXPECT_TRUE(files::IsDirectory(SeqDir(1)));
  EXPECT_TRUE(files::IsDirectory(SeqDir(2)));
}

TEST_F(MultiPreviousBootLogsTest, UnknownUptimeInNewestBootKeepsNewestAndDeletesOlder) {
  WriteBoot(/*seq=*/0, /*uptime=*/zx::hour(1));
  WriteBoot(/*seq=*/1, /*uptime=*/zx::hour(1));
  WriteBoot(/*seq=*/2, /*uptime=*/std::nullopt);

  RunLoopFor(zx::hour(1));
  MultiPreviousBootLogs previous_boot_logs = CreateLogs();

  EXPECT_FALSE(files::IsDirectory(SeqDir(0)));
  EXPECT_FALSE(files::IsDirectory(SeqDir(1)));
  EXPECT_TRUE(files::IsDirectory(SeqDir(2)));
}

TEST_F(MultiPreviousBootLogsTest, UnknownUptimeInMiddleBootKeepsMiddleAndDeletesOlder) {
  WriteBoot(/*seq=*/0, /*uptime=*/zx::hour(1));

  // Boot 1 (middle) lacks uptime. Its own age is computable from Boot 2's uptime, so Boot 1 is
  // kept, while Boot 0 is deleted because Boot 0's age is unknown.
  WriteBoot(/*seq=*/1, /*uptime=*/std::nullopt);
  WriteBoot(/*seq=*/2, /*uptime=*/zx::hour(2));

  RunLoopFor(zx::hour(1));
  MultiPreviousBootLogs previous_boot_logs = CreateLogs();

  EXPECT_FALSE(files::IsDirectory(SeqDir(0)));
  EXPECT_TRUE(files::IsDirectory(SeqDir(1)));
  EXPECT_TRUE(files::IsDirectory(SeqDir(2)));
}

TEST_F(MultiPreviousBootLogsTest, NegativeUptimeInMiddleBootKeepsMiddleAndDeletesOlder) {
  WriteBoot(/*seq=*/0, /*uptime=*/zx::hour(1));

  // Boot 1 (middle) has a negative uptime, which is treated as unknown. Its own age is computable
  // from Boot 2's uptime, so Boot 1 is kept, while Boot 0 is deleted.
  WriteBoot(/*seq=*/1, /*uptime=*/zx::sec(-1));
  WriteBoot(/*seq=*/2, /*uptime=*/zx::hour(2));

  RunLoopFor(zx::hour(1));
  MultiPreviousBootLogs previous_boot_logs = CreateLogs();

  EXPECT_FALSE(files::IsDirectory(SeqDir(0)));
  EXPECT_TRUE(files::IsDirectory(SeqDir(1)));
  EXPECT_TRUE(files::IsDirectory(SeqDir(2)));
}

TEST_F(MultiPreviousBootLogsTest, ScheduleExpiryTasksDeletesBootsAsTheyExpire) {
  // Boot 0: expires at 24h - 10h = 14h of current boot uptime.
  WriteBoot(/*seq=*/0, /*uptime=*/zx::hour(5));

  // Boot 1: uptime = 10h, expires at 24h of current boot uptime.
  WriteBoot(/*seq=*/1, /*uptime=*/zx::hour(10));

  MultiPreviousBootLogs previous_boot_logs = CreateLogs();

  RunLoopFor(zx::hour(13));
  EXPECT_TRUE(files::IsDirectory(SeqDir(0)));
  EXPECT_TRUE(files::IsDirectory(SeqDir(1)));

  // At 14h of uptime, Boot 0 expires and is deleted proactively.
  RunLoopFor(zx::hour(1));
  EXPECT_FALSE(files::IsDirectory(SeqDir(0)));
  EXPECT_TRUE(files::IsDirectory(SeqDir(1)));

  // At 24h of uptime, Boot 1 expires and is deleted proactively.
  RunLoopFor(zx::hour(10));
  EXPECT_FALSE(files::IsDirectory(SeqDir(1)));
}

TEST_F(MultiPreviousBootLogsTest, ScheduleExpiryTasksAccountsForElapsedUptimeOnComponentRestart) {
  WriteBoot(/*seq=*/0, /*uptime=*/zx::hour(10));

  // Simulate component restart 20h into the current boot (4h remaining until 24h expiry).
  RunLoopFor(zx::hour(20));
  MultiPreviousBootLogs restarted = CreateLogs();

  RunLoopFor(zx::hour(3));
  EXPECT_TRUE(files::IsDirectory(SeqDir(0)));

  RunLoopFor(zx::hour(1));
  EXPECT_FALSE(files::IsDirectory(SeqDir(0)));
}

TEST_F(MultiPreviousBootLogsTest, ToleratesMissingRootDirectory) {
  ASSERT_FALSE(files::IsDirectory(PreviousLogsDir()));

  MultiPreviousBootLogs previous_boot_logs = CreateLogs(/*max_previous_boots=*/2);
  EXPECT_THAT(
      Collect(previous_boot_logs),
      UnorderedElementsAre(
          Pair(feedback_data::kAttachmentLogSystemPrevious, AttachmentDataIs(Error::kMissingValue)),
          Pair("log.system.previous_boot_2.txt", AttachmentDataIs(Error::kMissingValue)),
          Pair(feedback_data::kAttachmentAnnotationsPreviousBoot,
               AttachmentDataIs(Error::kMissingValue)),
          Pair("annotations.previous_boot_2.json", AttachmentDataIs(Error::kMissingValue))));
}

TEST_F(MultiPreviousBootLogsTest, GetLazilyPrunesExpiredBoots) {
  timekeeper::TestClock test_clock;
  test_clock.SetBoot(zx::time_boot(0));

  const std::string kBoot1Annotations = R"({"system.boot-id.current": "boot-1"})";
  const std::string kBoot2Annotations = R"({"system.boot-id.current": "boot-2"})";
  WriteEncodedBoot(/*seq=*/0, "Log from boot 1", kBoot1Annotations,
                   BootInfo{.uptime = zx::hour(10)});
  WriteEncodedBoot(/*seq=*/1, "Log from boot 2", kBoot2Annotations,
                   BootInfo{.uptime = zx::hour(10)});

  MultiPreviousBootLogs previous_boot_logs = CreateLogs(
      /*max_previous_boots=*/2, /*max_previous_boot_age_uptime=*/zx::hour(24), &test_clock);

  // At 13h of current boot uptime, Boot 0's age is 13h + 10h = 23h (< 24h).
  test_clock.SetBoot(zx::time_boot(0) + zx::hour(13));
  EXPECT_THAT(
      Collect(previous_boot_logs),
      UnorderedElementsAre(
          Pair(feedback_data::kAttachmentLogSystemPrevious, AttachmentDataIs("Log from boot 2")),
          Pair("log.system.previous_boot_2.txt", AttachmentDataIs("Log from boot 1")),
          Pair(feedback_data::kAttachmentAnnotationsPreviousBoot,
               AttachmentDataIs(kBoot2Annotations)),
          Pair("annotations.previous_boot_2.json", AttachmentDataIs(kBoot1Annotations))));
  EXPECT_TRUE(files::IsDirectory(SeqDir(0)));
  EXPECT_TRUE(files::IsDirectory(SeqDir(1)));

  // Advance past Boot 0's 24h expiry without running delayed tasks.
  test_clock.SetBoot(zx::time_boot(0) + zx::hour(15));
  EXPECT_THAT(
      Collect(previous_boot_logs),
      UnorderedElementsAre(
          Pair(feedback_data::kAttachmentLogSystemPrevious, AttachmentDataIs("Log from boot 2")),
          Pair("log.system.previous_boot_2.txt", AttachmentDataIs(Error::kMissingValue)),
          Pair(feedback_data::kAttachmentAnnotationsPreviousBoot,
               AttachmentDataIs(kBoot2Annotations)),
          Pair("annotations.previous_boot_2.json", AttachmentDataIs(Error::kMissingValue))));
  EXPECT_FALSE(files::IsDirectory(SeqDir(0)));
  EXPECT_TRUE(files::IsDirectory(SeqDir(1)));
}

TEST_F(MultiPreviousBootLogsTest, DoesNotDeleteAfterDestruction) {
  WriteBoot(/*seq=*/0, /*uptime=*/zx::hour(10));

  {
    MultiPreviousBootLogs previous_boot_logs = CreateLogs();
    EXPECT_TRUE(files::IsDirectory(SeqDir(0)));
  }

  RunLoopFor(zx::hour(24));
  EXPECT_TRUE(files::IsDirectory(SeqDir(0)));
}

TEST_F(MultiPreviousBootLogsTest, DeletesAlreadyExpiredBootsAtConstruction) {
  WriteBoot(/*seq=*/0, /*uptime=*/zx::hour(10));

  // Simulate component restart after suspend where boot uptime has already passed max age even
  // though monotonic runtime has not.
  timekeeper::TestClock test_clock;
  test_clock.SetBoot(zx::time_boot(0) + zx::hour(25));
  test_clock.SetMonotonic(zx::time_monotonic(0) + zx::hour(1));

  MultiPreviousBootLogs previous_boot_logs = CreateLogs(
      /*max_previous_boots=*/5, /*max_previous_boot_age_uptime=*/zx::hour(24), &test_clock);
  EXPECT_FALSE(files::IsDirectory(SeqDir(0)));
}

TEST_F(MultiPreviousBootLogsTest, PrunesMultiDigitSequenceNumbersInNumericOrder) {
  WriteBoot(/*seq=*/2, /*uptime=*/zx::hour(1));
  WriteBoot(/*seq=*/9, /*uptime=*/zx::hour(1));
  WriteBoot(/*seq=*/10, /*uptime=*/zx::hour(1));

  MultiPreviousBootLogs previous_boot_logs = CreateLogs(/*max_previous_boots=*/2);

  EXPECT_FALSE(files::IsDirectory(SeqDir(2)));
  EXPECT_TRUE(files::IsDirectory(SeqDir(9)));
  EXPECT_TRUE(files::IsDirectory(SeqDir(10)));
}

TEST_F(MultiPreviousBootLogsTest, ScheduleExpiryTasksRecoversFromEarlyWakeup) {
  WriteBoot(/*seq=*/0, /*uptime=*/zx::hour(10));

  // Advance AsyncTestClock ahead of async_now(dispatcher) on the same tick so the initial delayed
  // task fires 1ns before boot 0's expiry.
  (void)Clock()->BootNow();
  MultiPreviousBootLogs previous_boot_logs = CreateLogs();

  // The initial task wakes up 1ns early, leaves Boot 0 intact, and reschedules for the remaining
  // 1ns.
  EXPECT_TRUE(RunLoopFor(zx::hour(24) - zx::nsec(1)));
  EXPECT_TRUE(files::IsDirectory(SeqDir(0)));

  EXPECT_TRUE(RunLoopFor(zx::nsec(1)));
  EXPECT_FALSE(files::IsDirectory(SeqDir(0)));
}

}  // namespace
}  // namespace forensics::feedback
