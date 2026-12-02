// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/feedback_data/system_log_recorder/log_files.h"

#include <string>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/lib/files/directory.h"
#include "src/lib/files/file.h"
#include "src/lib/files/path.h"
#include "src/lib/files/scoped_temp_dir.h"

namespace forensics::feedback_data::system_log_recorder {
namespace {

using ::testing::ElementsAre;
using ::testing::IsEmpty;

class LogFilesTest : public ::testing::Test {
 protected:
  void WriteFile(const std::string& name) { ASSERT_TRUE(files::WriteFile(Path(name), "content")); }

  void CreateDirectory(const std::string& name) { ASSERT_TRUE(files::CreateDirectory(Path(name))); }

  const std::string& Dir() { return temp_dir_.path(); }

  std::string Path(const std::string& name) { return files::JoinPath(temp_dir_.path(), name); }

 private:
  files::ScopedTempDir temp_dir_;
};

TEST_F(LogFilesTest, LogFilePath) {
  EXPECT_EQ(LogFilePath(Dir(), 0), Path("0"));
  EXPECT_EQ(LogFilePath(Dir(), 42), Path("42"));
}

TEST_F(LogFilesTest, GetPreviousBootDirsOldestFirst) {
  CreateDirectory("10");
  CreateDirectory("2");
  CreateDirectory("0");
  CreateDirectory("notes");
  WriteFile("5");

  EXPECT_THAT(GetPreviousBootDirs(Dir(), LogOrder::kOldestFirst),
              ElementsAre(Path("0"), Path("2"), Path("10")));
}

TEST_F(LogFilesTest, GetPreviousBootDirsNewestFirst) {
  CreateDirectory("10");
  CreateDirectory("2");
  CreateDirectory("0");

  EXPECT_THAT(GetPreviousBootDirs(Dir(), LogOrder::kNewestFirst),
              ElementsAre(Path("10"), Path("2"), Path("0")));
}

TEST_F(LogFilesTest, GetPreviousBootDirsMissingOrEmpty) {
  EXPECT_THAT(GetPreviousBootDirs(Dir(), LogOrder::kOldestFirst), IsEmpty());
  EXPECT_THAT(GetPreviousBootDirs(Path("missing"), LogOrder::kNewestFirst), IsEmpty());
}

TEST_F(LogFilesTest, NextPreviousBootDirEmptyOrMissing) {
  EXPECT_EQ(NextPreviousBootDir(Dir()), Path("0"));
  EXPECT_EQ(NextPreviousBootDir(Path("missing")), files::JoinPath(Path("missing"), "0"));
}

TEST_F(LogFilesTest, NextPreviousBootDirUsesNumericMax) {
  CreateDirectory("10");
  CreateDirectory("2");
  CreateDirectory("0");
  CreateDirectory("notes");
  WriteFile("99");

  EXPECT_EQ(NextPreviousBootDir(Dir()), Path("11"));
}

TEST_F(LogFilesTest, GetLogFilesOldestFirst) {
  WriteFile("10");
  WriteFile("2");
  WriteFile("0");
  WriteFile("boot_info.json");
  WriteFile("annotations.json");
  CreateDirectory("5");

  EXPECT_THAT(
      GetLogFiles(Dir(), LogOrder::kOldestFirst),
      ElementsAre(LogFile{.number = 0, .path = Path("0")}, LogFile{.number = 2, .path = Path("2")},
                  LogFile{.number = 10, .path = Path("10")}));
}

TEST_F(LogFilesTest, GetLogFilesNewestFirst) {
  WriteFile("10");
  WriteFile("2");
  WriteFile("0");

  EXPECT_THAT(GetLogFiles(Dir(), LogOrder::kNewestFirst),
              ElementsAre(LogFile{.number = 10, .path = Path("10")},
                          LogFile{.number = 2, .path = Path("2")},
                          LogFile{.number = 0, .path = Path("0")}));
}

TEST_F(LogFilesTest, GetLogFilesMissingOrEmpty) {
  EXPECT_THAT(GetLogFiles(Dir(), LogOrder::kOldestFirst), IsEmpty());
  EXPECT_THAT(GetLogFiles(Path("missing"), LogOrder::kNewestFirst), IsEmpty());
}

TEST_F(LogFilesTest, HasLogFilesMissingDirectory) { EXPECT_FALSE(HasLogFiles(Path("missing"))); }

TEST_F(LogFilesTest, HasLogFilesEmptyDirectory) { EXPECT_FALSE(HasLogFiles(Dir())); }

TEST_F(LogFilesTest, HasLogFilesIgnoresNonLogEntries) {
  WriteFile("boot_info.json");
  WriteFile("annotations.json");
  CreateDirectory("1");

  EXPECT_FALSE(HasLogFiles(Dir()));
}

TEST_F(LogFilesTest, HasLogFilesTrueWhenLogFileExists) {
  WriteFile("0");

  EXPECT_TRUE(HasLogFiles(Dir()));
}

}  // namespace
}  // namespace forensics::feedback_data::system_log_recorder
