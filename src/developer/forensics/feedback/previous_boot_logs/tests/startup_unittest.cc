// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/feedback/previous_boot_logs/startup.h"

#include <lib/zx/time.h>

#include <cstdint>
#include <memory>
#include <optional>
#include <set>
#include <string>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/developer/forensics/feedback/annotations/constants.h"
#include "src/developer/forensics/feedback/constants.h"
#include "src/developer/forensics/feedback/previous_boot_logs/boot_info.h"
#include "src/developer/forensics/feedback_data/constants.h"
#include "src/developer/forensics/feedback_data/system_log_recorder/encoding/production_encoding.h"
#include "src/developer/forensics/testing/stubs/cobalt_logger_factory.h"
#include "src/developer/forensics/testing/unit_test_fixture.h"
#include "src/developer/forensics/utils/cobalt/logger.h"
#include "src/developer/forensics/utils/errors.h"
#include "src/developer/forensics/utils/storage_size.h"
#include "src/lib/files/directory.h"
#include "src/lib/files/file.h"
#include "src/lib/files/path.h"
#include "src/lib/files/scoped_temp_dir.h"
#include "src/lib/timekeeper/test_clock.h"

namespace forensics::feedback {
namespace {

using ::testing::AllOf;
using ::testing::HasSubstr;
using ::testing::Not;
using ::testing::Test;
using ::testing::TestParamInfo;
using ::testing::Values;
using ::testing::WithParamInterface;

constexpr char kPreviousBootLog[] = "[00124.000][07559][07687][] INFO: previous boot log\n";

void WriteLogs(const std::string& logs_dir, const std::string& log) {
  ASSERT_TRUE(files::CreateDirectory(logs_dir));
  feedback_data::system_log_recorder::ProductionEncoder encoder;
  ASSERT_TRUE(files::WriteFile(files::JoinPath(logs_dir, "0"), encoder.Encode(log)));
}

class SingleBootStartupTest : public UnitTestFixture {
 public:
  SingleBootStartupTest() : cobalt_(dispatcher(), services(), &clock_) {
    SetUpCobaltServer(std::make_unique<stubs::CobaltLoggerFactory>(dispatcher()));
  }

 protected:
  std::string Path(const std::string& name) { return files::JoinPath(temp_dir_.path(), name); }

  SingleBootStartupPaths TestPaths() {
    return {
        .current_logs_dir = Path("current_system_logs"),
        .previous_logs_dir = Path("previous_system_logs"),
        .previous_logs_file = Path("log.system.previous_boot.txt"),
    };
  }

  std::string SeqDir(const uint64_t seq) {
    return files::JoinPath(Path("previous_system_logs"), std::to_string(seq));
  }

  cobalt::Logger* Cobalt() { return &cobalt_; }

 private:
  timekeeper::TestClock clock_;
  cobalt::Logger cobalt_;
  files::ScopedTempDir temp_dir_;
};

TEST_F(SingleBootStartupTest, DecodesLogsAndDeletesPreviousLogsDir) {
  const SingleBootStartupPaths paths = TestPaths();
  WriteLogs(paths.current_logs_dir, kPreviousBootLog);
  ASSERT_TRUE(files::CreateDirectory(SeqDir(0)));
  ASSERT_TRUE(files::WriteFile(files::JoinPath(SeqDir(0), "0"), "old_log"));

  PrepareSinglePreviousBootLogs(Cobalt(), /*total_size=*/StorageSize::Kilobytes(64), paths);

  EXPECT_FALSE(files::IsDirectory(paths.current_logs_dir));
  EXPECT_FALSE(files::IsDirectory(paths.previous_logs_dir));

  std::string contents;
  ASSERT_TRUE(files::ReadFileToString(paths.previous_logs_file, &contents));
  EXPECT_EQ(contents, kPreviousBootLog);
}

TEST_F(SingleBootStartupTest, DeletesPreviousLogsDirWithoutCurrentLogs) {
  const SingleBootStartupPaths paths = TestPaths();
  ASSERT_TRUE(files::CreateDirectory(SeqDir(0)));
  ASSERT_TRUE(files::WriteFile(files::JoinPath(SeqDir(0), "0"), "old_log"));

  PrepareSinglePreviousBootLogs(Cobalt(), /*total_size=*/StorageSize::Kilobytes(64), paths);

  EXPECT_FALSE(files::IsFile(paths.previous_logs_file));
  EXPECT_FALSE(files::IsDirectory(paths.previous_logs_dir));
}

TEST_F(SingleBootStartupTest, DeletesLeftoverAnnotationsWhenCurrentLogsMissing) {
  const SingleBootStartupPaths paths = TestPaths();
  ASSERT_TRUE(files::CreateDirectory(paths.current_logs_dir));
  const std::string annotations_path =
      files::JoinPath(paths.current_logs_dir, feedback_data::kAttachmentAnnotations);
  ASSERT_TRUE(files::WriteFile(annotations_path, R"({"build.version":"stale"})"));
  ASSERT_TRUE(files::CreateDirectory(SeqDir(0)));

  PrepareSinglePreviousBootLogs(Cobalt(), /*total_size=*/StorageSize::Kilobytes(64), paths);

  EXPECT_FALSE(files::IsFile(paths.previous_logs_file));
  EXPECT_FALSE(files::IsFile(annotations_path));
  EXPECT_FALSE(files::IsDirectory(paths.previous_logs_dir));
}

class MultiBootStartupTest : public Test {
 protected:
  std::string Path(const std::string& name) { return files::JoinPath(temp_dir_.path(), name); }

  MultiBootStartupPaths TestPaths() {
    return {
        .current_logs_dir = Path("current_system_logs"),
        .previous_logs_dir = Path("previous_system_logs"),
        .previous_utc_boot_difference = Path("previous_utc_boot_difference.txt"),
    };
  }

  std::string SeqDir(const uint64_t seq) {
    return files::JoinPath(Path("previous_system_logs"), std::to_string(seq));
  }

  std::optional<BootInfo> ReadBootInfo(const uint64_t seq) {
    std::string json;
    if (!files::ReadFileToString(files::JoinPath(SeqDir(seq), kBootInfoFilename), &json)) {
      return std::nullopt;
    }
    return BootInfo::FromJson(json);
  }

 private:
  files::ScopedTempDir temp_dir_;
};

TEST_F(MultiBootStartupTest, RotatesLogsAndCarriesAnnotations) {
  const MultiBootStartupPaths paths = TestPaths();
  WriteLogs(paths.current_logs_dir, kPreviousBootLog);
  ASSERT_TRUE(files::WriteFile(paths.previous_utc_boot_difference, "100\n"));

  const std::set<std::string> default_annotations = {
      "build.version",
      "excluded.key",
      "missing.key",
  };
  const std::set<std::string> excluded_annotations = {"excluded.key"};

  PrepareMultiPreviousBootLogs(/*previous_boot_uptime=*/zx::hour(2),
                               /*current_startup_annotations=*/
                               {
                                   {kSystemBootIdPreviousKey, ErrorOrString("boot-0")},
                                   {"build.version", ErrorOrString("1.0")},
                                   {"excluded.key", ErrorOrString("secret")},
                                   {"unlisted.key", ErrorOrString("ignored")},
                                   {"missing.key", ErrorOrString(Error::kMissingValue)},
                               },
                               default_annotations, excluded_annotations, paths);

  EXPECT_TRUE(files::IsFile(files::JoinPath(SeqDir(0), "0")));
  EXPECT_EQ(ReadBootInfo(0), (BootInfo{
                                 .boot_id = "boot-0",
                                 .uptime = zx::hour(2),
                                 .utc_boot_difference = zx::nsec(100),
                             }));

  // Boot 1's allowed startup annotations were written into current_logs_dir for the next boot's
  // rotation, excluding missing values, product-excluded keys, and keys not in default_annotations.
  std::string current_annotations;
  ASSERT_TRUE(files::ReadFileToString(
      files::JoinPath(paths.current_logs_dir, feedback_data::kAttachmentAnnotations),
      &current_annotations));
  EXPECT_THAT(current_annotations,
              AllOf(HasSubstr("1.0"), Not(HasSubstr("excluded.key")),
                    Not(HasSubstr("unlisted.key")), Not(HasSubstr("missing.key"))));

  // Simulate boot 1 writing logs and boot 2 rotating them into sequence 1 alongside boot 1's
  // startup annotations.
  WriteLogs(paths.current_logs_dir, kPreviousBootLog);
  ASSERT_TRUE(files::WriteFile(paths.previous_utc_boot_difference, "200"));

  PrepareMultiPreviousBootLogs(/*previous_boot_uptime=*/zx::hour(3),
                               /*current_startup_annotations=*/
                               {
                                   {kSystemBootIdPreviousKey, ErrorOrString("boot-1")},
                                   {"build.version", ErrorOrString("2.0")},
                               },
                               default_annotations, excluded_annotations, paths);

  std::string rotated_annotations;
  ASSERT_TRUE(files::ReadFileToString(
      files::JoinPath(SeqDir(1), feedback_data::kAttachmentAnnotations), &rotated_annotations));
  EXPECT_THAT(rotated_annotations, HasSubstr("1.0"));
  EXPECT_EQ(ReadBootInfo(1), (BootInfo{
                                 .boot_id = "boot-1",
                                 .uptime = zx::hour(3),
                                 .utc_boot_difference = zx::nsec(200),
                             }));

  std::string updated_current_annotations;
  ASSERT_TRUE(files::ReadFileToString(
      files::JoinPath(paths.current_logs_dir, feedback_data::kAttachmentAnnotations),
      &updated_current_annotations));
  EXPECT_THAT(updated_current_annotations, AllOf(HasSubstr("2.0"), Not(HasSubstr("1.0"))));
}

TEST_F(MultiBootStartupTest, CreatesBootInfoOnlyDirWhenCurrentLogsMissing) {
  const MultiBootStartupPaths paths = TestPaths();
  ASSERT_FALSE(files::IsDirectory(paths.current_logs_dir));
  ASSERT_TRUE(files::WriteFile(paths.previous_utc_boot_difference, "not-a-number"));

  PrepareMultiPreviousBootLogs(/*previous_boot_uptime=*/zx::hour(1),
                               /*current_startup_annotations=*/
                               {
                                   {kSystemBootIdPreviousKey, ErrorOrString("boot-1")},
                               },
                               /*default_annotations=*/{}, /*excluded_annotations=*/{}, paths);

  EXPECT_TRUE(files::IsDirectory(SeqDir(0)));
  EXPECT_EQ(ReadBootInfo(0), (BootInfo{
                                 .boot_id = "boot-1",
                                 .uptime = zx::hour(1),
                                 .utc_boot_difference = std::nullopt,
                             }));
}

struct MissingBootIdParam {
  std::string test_name;
  Annotations startup_annotations;
};

class MissingMetadataStartupTest : public MultiBootStartupTest,
                                   public WithParamInterface<MissingBootIdParam> {};

INSTANTIATE_TEST_SUITE_P(
    WithMissingOrInvalidBootId, MissingMetadataStartupTest,
    Values(MissingBootIdParam{.test_name = "MissingKey", .startup_annotations = {}},
           MissingBootIdParam{
               .test_name = "ErrorValue",
               .startup_annotations = {
                   {kSystemBootIdPreviousKey, ErrorOrString(Error::kMissingValue)}},
           },
           MissingBootIdParam{
               .test_name = "EmptyString",
               .startup_annotations = {{kSystemBootIdPreviousKey, ErrorOrString("")}},
           }),
    [](const TestParamInfo<MissingBootIdParam>& info) { return info.param.test_name; });

TEST_P(MissingMetadataStartupTest, WritesNulloptBootInfoFields) {
  const MultiBootStartupPaths paths = TestPaths();
  const MissingBootIdParam& param = GetParam();

  PrepareMultiPreviousBootLogs(/*previous_boot_uptime=*/std::nullopt, param.startup_annotations,
                               /*default_annotations=*/{}, /*excluded_annotations=*/{}, paths);

  EXPECT_EQ(ReadBootInfo(0), (BootInfo{
                                 .boot_id = std::nullopt,
                                 .uptime = std::nullopt,
                                 .utc_boot_difference = std::nullopt,
                             }));
}

TEST_F(MultiBootStartupTest, ClearsLogsAndWritesCurrentAnnotationsWhenRotateFails) {
  const MultiBootStartupPaths paths = TestPaths();
  WriteLogs(paths.current_logs_dir, kPreviousBootLog);
  const std::string annotations_path =
      files::JoinPath(paths.current_logs_dir, feedback_data::kAttachmentAnnotations);
  ASSERT_TRUE(files::WriteFile(annotations_path, R"({"build.version":"previous"})"));

  // Existing boot 0 plus a regular file at sequence 1 causes rename(current_logs_dir, SeqDir(1))
  // to fail with ENOTDIR.
  ASSERT_TRUE(files::CreateDirectory(SeqDir(0)));
  ASSERT_TRUE(files::WriteFile(files::JoinPath(SeqDir(0), "0"), "old_log"));
  ASSERT_TRUE(files::WriteFile(SeqDir(1), "blocking_file"));

  PrepareMultiPreviousBootLogs(/*previous_boot_uptime=*/zx::hour(1),
                               /*current_startup_annotations=*/
                               {
                                   {"build.version", ErrorOrString("current")},
                               },
                               /*default_annotations=*/{"build.version"},
                               /*excluded_annotations=*/{}, paths);

  EXPECT_FALSE(files::IsDirectory(paths.previous_logs_dir));
  EXPECT_FALSE(files::IsFile(files::JoinPath(paths.current_logs_dir, "0")));

  std::string annotations;
  ASSERT_TRUE(files::ReadFileToString(annotations_path, &annotations));
  EXPECT_THAT(annotations, AllOf(HasSubstr("current"), Not(HasSubstr("previous"))));
}

}  // namespace
}  // namespace forensics::feedback
