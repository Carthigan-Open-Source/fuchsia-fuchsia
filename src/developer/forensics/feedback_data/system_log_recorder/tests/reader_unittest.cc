// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/feedback_data/system_log_recorder/reader.h"

#include <lib/inspect/cpp/vmo/types.h>
#include <lib/syslog/cpp/log_level.h>

#include <memory>
#include <vector>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/developer/forensics/feedback_data/system_log_recorder/encoding/identity_decoder.h"
#include "src/developer/forensics/feedback_data/system_log_recorder/encoding/identity_encoder.h"
#include "src/developer/forensics/feedback_data/system_log_recorder/log_message_store.h"
#include "src/developer/forensics/feedback_data/system_log_recorder/writer.h"
#include "src/developer/forensics/testing/log_message.h"
#include "src/developer/forensics/utils/log_format.h"
#include "src/developer/forensics/utils/redact/redactor.h"
#include "src/lib/files/file.h"
#include "src/lib/files/path.h"
#include "src/lib/files/scoped_temp_dir.h"
#include "src/lib/fxl/strings/join_strings.h"

namespace forensics {
namespace feedback_data {
namespace system_log_recorder {
namespace {

::fpromise::result<fuchsia_logger::LogMessage, std::string> BuildLogMessage(
    const int32_t severity, const std::string& text,
    const zx::duration timestamp_offset = zx::duration(0),
    const std::vector<std::string>& tags = {}) {
  return ::fpromise::ok(forensics::BuildLogMessage(severity, text, timestamp_offset, tags));
}

// Only change "X" for one character. i.e. X -> 12 is not allowed.
const StorageSize kMaxLogLineSize =
    StorageSize::Bytes(Format(BuildLogMessage(FUCHSIA_LOG_INFO, "line X").value()).size());

const StorageSize kMaxDecompressedSize = StorageSize::Kilobytes(256);
const StorageSize kTotalLogSize = StorageSize::Kilobytes(256);

std::unique_ptr<Encoder> MakeIdentityEncoder() {
  return std::unique_ptr<Encoder>(new IdentityEncoder());
}

std::string MakeLogFilePath(files::ScopedTempDir& temp_dir, const size_t file_num) {
  return files::JoinPath(temp_dir.path(), std::to_string(file_num));
}

TEST(ReaderTest, MergeRepeatedMessages) {
  // Merge repeated consecutive message together.
  // Test:
  // Input = msg_0 x123 x1, msg_1 x5 x2.
  // Output = msg_0 x124, msg_1 x7.
  //
  // Note: x123 = Last message repeated 123 times.

  files::ScopedTempDir temp_dir;

  // Write input: msg_0 x123 x1, msg_1 x5 x2.
  EXPECT_TRUE(
      files::WriteFile(MakeLogFilePath(temp_dir, 0u), R"([00001.000][07559][07687][] INFO: line 0
!!! MESSAGE REPEATED 123 MORE TIMES !!!
!!! MESSAGE REPEATED 1 MORE TIME !!!
[00001.000][07559][07687][] INFO: line 1
!!! MESSAGE REPEATED 5 MORE TIMES !!!
!!! MESSAGE REPEATED 2 MORE TIMES !!!
!!! MESSAGE REPEATED FOR 3 SECONDS !!!
!!! MESSAGE REPEATED 70 MORE TIMES !!!
!!! MESSAGE REPEATED 2 MORE TIMES !!!
)"));

  IdentityDecoder decoder;

  const fit::result<ReaderError, ConcatenateResult> result =
      Concatenate(temp_dir.path(), kMaxDecompressedSize, &decoder);
  ASSERT_TRUE(result.is_ok());

  // Verify output, expect: msg_0 x124 msg_1 x7.
  EXPECT_EQ(result->logs, R"([00001.000][07559][07687][] INFO: line 0
!!! MESSAGE REPEATED 124 MORE TIMES !!!
[00001.000][07559][07687][] INFO: line 1
!!! MESSAGE REPEATED 7 MORE TIMES !!!
!!! MESSAGE REPEATED FOR 3 SECONDS !!!
!!! MESSAGE REPEATED 72 MORE TIMES !!!
)");
  EXPECT_FALSE(result->is_at_capacity);
  EXPECT_EQ(result->deduplicated_message_count, 2u);
  EXPECT_EQ(result->message_count, 205u);
  EXPECT_EQ(result->first_timestamp, zx::time_boot(zx::sec(1).to_nsecs()));
  EXPECT_EQ(result->last_timestamp, zx::time_boot(zx::sec(1).to_nsecs()));
}

TEST(ReaderTest, SortsMessagesNoTimeTagOnly) {
  // Output messages even if no time tag is found. This can happen if the file could not be
  // decoded.
  files::ScopedTempDir temp_dir;

  const std::string message = "!!! CANNOT DECODE!!!\n!!! CANNOT DECODE!!\n";

  EXPECT_TRUE(files::WriteFile(MakeLogFilePath(temp_dir, 0u), message));

  IdentityDecoder decoder;

  const fit::result<ReaderError, ConcatenateResult> result =
      Concatenate(temp_dir.path(), kMaxDecompressedSize, &decoder);
  ASSERT_TRUE(result.is_ok());
  EXPECT_EQ(result->logs, message);
  EXPECT_FALSE(result->is_at_capacity);
  EXPECT_EQ(result->deduplicated_message_count, 0u);
  EXPECT_EQ(result->message_count, 0u);
  EXPECT_FALSE(result->first_timestamp.has_value());
  EXPECT_FALSE(result->last_timestamp.has_value());
}

TEST(ReaderTest, SortsMessagesMixed) {
  // Output header + sorted log messages
  files::ScopedTempDir temp_dir;

  const std::string header = "!!! CANNOT DECODE!!!\n!!! CANNOT DECODE!!";
  const std::string msg_0 = "[00002.000][07559][07687][] INFO: line 0";
  const std::string msg_1 = "[00001.000][07559][07687][] INFO: line 1";

  using logs = std::vector<std::string>;
  // The logs expect end-of-line at the end of file.
  const std::string input_message = fxl::JoinStrings((logs){header, msg_0, msg_1}, "\n") + "\n";
  const std::string output_message = fxl::JoinStrings((logs){header, msg_1, msg_0}, "\n") + "\n";

  EXPECT_TRUE(files::WriteFile(MakeLogFilePath(temp_dir, 0u), input_message));

  IdentityDecoder decoder;

  const fit::result<ReaderError, ConcatenateResult> result =
      Concatenate(temp_dir.path(), kMaxDecompressedSize, &decoder);
  ASSERT_TRUE(result.is_ok());
  EXPECT_EQ(result->logs, output_message);
  EXPECT_FALSE(result->is_at_capacity);
  EXPECT_EQ(result->deduplicated_message_count, 2u);
  EXPECT_EQ(result->message_count, 2u);
  EXPECT_EQ(result->first_timestamp, zx::time_boot(zx::sec(1).to_nsecs()));
  EXPECT_EQ(result->last_timestamp, zx::time_boot(zx::sec(2).to_nsecs()));
}

TEST(ReaderTest, SortsMessages) {
  files::ScopedTempDir temp_dir;

  IdentityRedactor redactor(inspect::BoolProperty{});
  LogMessageStore store(StorageSize::Kilobytes(8), StorageSize::Kilobytes(8), &redactor,
                        MakeIdentityEncoder(), /*ignore_before_timestamp=*/std::nullopt);
  SystemLogWriter writer(temp_dir.path(), /*max_num_files=*/1u, kTotalLogSize,
                         std::make_unique<IdentityDecoder>(), /*previous_logs_dir=*/std::nullopt);

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0", zx::msec(0))));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 3", zx::msec(3))));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 2", zx::msec(2))));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1", zx::msec(1))));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1.1", zx::msec(1))));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "duplicated line", zx::msec(5))));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "duplicated line", zx::msec(6))));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "duplicated line", zx::msec(7))));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "multi\nline\nmessage", zx::msec(4))));
  writer.Write(store.Consume());

  IdentityDecoder decoder;

  const fit::result<ReaderError, ConcatenateResult> result =
      Concatenate(temp_dir.path(), kMaxDecompressedSize, &decoder);
  ASSERT_TRUE(result.is_ok());
  EXPECT_EQ(result->compression_ratio, 1.0);
  EXPECT_EQ(result->logs, R"([15604.000][07559][07687][] INFO: line 0
[15604.001][07559][07687][] INFO: line 1
[15604.001][07559][07687][] INFO: line 1.1
[15604.002][07559][07687][] INFO: line 2
[15604.003][07559][07687][] INFO: line 3
[15604.004][07559][07687][] INFO: multi
line
message
[15604.005][07559][07687][] INFO: duplicated line
!!! MESSAGE REPEATED 2 MORE TIMES !!!
)");
  EXPECT_FALSE(result->is_at_capacity);
  EXPECT_EQ(result->deduplicated_message_count, 7u);
  EXPECT_EQ(result->message_count, 9u);
  EXPECT_EQ(result->first_timestamp, zx::time_boot(zx::sec(15604).to_nsecs()));
  EXPECT_EQ(result->last_timestamp, zx::time_boot((zx::sec(15604) + zx::msec(5)).to_nsecs()));
}

TEST(ReaderTest, SortsMessagesDifferentTimestampLength) {
  // Sort correctly when the timestamp has different length.
  files::ScopedTempDir temp_dir;

  const std::string msg_0 = "[100000000.000][07559][07687][] INFO: line 0";
  const std::string msg_1 = "[20000000.000][07559][07687][] INFO: line 1";
  const std::string msg_2 = "[3000000.000][07559][07687][] INFO: line 2";
  const std::string msg_3 = "[400000.000][07559][07687][] INFO: line 3";
  const std::string msg_4 = "[50000.000][07559][07687][] INFO: line 4";

  using logs = std::vector<std::string>;
  // The logs expect end-of-line at the end of file.
  const std::string input_message =
      fxl::JoinStrings((logs){msg_0, msg_1, msg_2, msg_3, msg_4}, "\n") + "\n";
  const std::string output_message =
      fxl::JoinStrings((logs){msg_4, msg_3, msg_2, msg_1, msg_0}, "\n") + "\n";

  EXPECT_TRUE(files::WriteFile(MakeLogFilePath(temp_dir, 0u), input_message));

  IdentityDecoder decoder;

  const fit::result<ReaderError, ConcatenateResult> result =
      Concatenate(temp_dir.path(), kMaxDecompressedSize, &decoder);
  ASSERT_TRUE(result.is_ok());
  EXPECT_EQ(result->logs, output_message);
  EXPECT_EQ(result->first_timestamp, zx::time_boot(zx::sec(50000).to_nsecs()));
  EXPECT_EQ(result->last_timestamp, zx::time_boot(zx::sec(100000000).to_nsecs()));
}

TEST(ReaderTest, SortsMessagesUnpaddedTimestamps) {
  files::ScopedTempDir temp_dir;

  const std::string msg_0 = "[10.000][07559][07687][] INFO: line 0";
  const std::string msg_1 = "[00002.000][07559][07687][] INFO: line 1";

  const std::string input_message =
      fxl::JoinStrings(std::vector<std::string>{msg_0, msg_1}, "\n") + "\n";
  const std::string output_message =
      fxl::JoinStrings(std::vector<std::string>{msg_1, msg_0}, "\n") + "\n";

  EXPECT_TRUE(files::WriteFile(MakeLogFilePath(temp_dir, 0u), input_message));

  IdentityDecoder decoder;

  const fit::result<ReaderError, ConcatenateResult> result =
      Concatenate(temp_dir.path(), kMaxDecompressedSize, &decoder);
  ASSERT_TRUE(result.is_ok());
  EXPECT_EQ(result->logs, output_message);
}

TEST(ReaderTest, TreatsInvalidHeadersAsContinuationLines) {
  files::ScopedTempDir temp_dir;

  const std::string leading = "[00000.5][07559][07687][] INFO: leading non-3-digit msecs";
  const std::string msg_0 =
      "[00002.000][07559][07687][] INFO: line 0\n"
      "[00000.5][07559][07687][] INFO: non-3-digit msecs\n"
      "[4294967296.000][07559][07687][] INFO: seconds overflow";
  const std::string msg_1 = "[00001.000][07559][07687][] INFO: line 1";

  const std::string input_message =
      fxl::JoinStrings(std::vector<std::string>{leading, msg_0, msg_1}, "\n") + "\n";
  const std::string output_message =
      fxl::JoinStrings(std::vector<std::string>{leading, msg_1, msg_0}, "\n") + "\n";

  EXPECT_TRUE(files::WriteFile(MakeLogFilePath(temp_dir, 0u), input_message));

  IdentityDecoder decoder;

  const fit::result<ReaderError, ConcatenateResult> result =
      Concatenate(temp_dir.path(), kMaxDecompressedSize, &decoder);
  ASSERT_TRUE(result.is_ok());
  EXPECT_EQ(result->logs, output_message);
}

TEST(ReaderTest, SortsMessagesMultipleFiles) {
  files::ScopedTempDir temp_dir;

  // Set the block and buffer to both hold 4 log messages.
  IdentityRedactor redactor(inspect::BoolProperty{});
  LogMessageStore store(kMaxLogLineSize * 4, kMaxLogLineSize * 4, &redactor, MakeIdentityEncoder(),
                        /*ignore_before_timestamp=*/std::nullopt);
  SystemLogWriter writer(temp_dir.path(), /*max_num_files=*/8u, kTotalLogSize,
                         std::make_unique<IdentityDecoder>(), /*previous_logs_dir=*/std::nullopt);

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0", zx::msec(0))));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 3", zx::msec(3))));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 2", zx::msec(2))));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1", zx::msec(1))));
  writer.Write(store.Consume());

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line11", zx::msec(1))));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "dup", zx::msec(5))));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "dup", zx::msec(6))));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "dup", zx::msec(7))));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line\n4", zx::msec(4))));
  writer.Write(store.Consume());

  IdentityDecoder decoder;

  const fit::result<ReaderError, ConcatenateResult> result =
      Concatenate(temp_dir.path(), kMaxDecompressedSize, &decoder);
  ASSERT_TRUE(result.is_ok());
  EXPECT_EQ(result->compression_ratio, 1.0);
  EXPECT_EQ(result->logs, R"([15604.000][07559][07687][] INFO: line 0
[15604.001][07559][07687][] INFO: line 1
[15604.001][07559][07687][] INFO: line11
[15604.002][07559][07687][] INFO: line 2
[15604.003][07559][07687][] INFO: line 3
[15604.004][07559][07687][] INFO: line
4
[15604.005][07559][07687][] INFO: dup
!!! MESSAGE REPEATED 2 MORE TIMES !!!
)");
  EXPECT_FALSE(result->is_at_capacity);
  EXPECT_EQ(result->deduplicated_message_count, 7u);
  EXPECT_EQ(result->message_count, 9u);
  EXPECT_EQ(result->first_timestamp, zx::time_boot(zx::sec(15604).to_nsecs()));
  EXPECT_EQ(result->last_timestamp, zx::time_boot((zx::sec(15604) + zx::msec(5)).to_nsecs()));
}

TEST(ReaderTest, PreservesSingleLineLog) {
  files::ScopedTempDir temp_dir;

  const std::string message = "[15604.000][07559][07687][] INFO: line 0\n";
  EXPECT_TRUE(files::WriteFile(MakeLogFilePath(temp_dir, 0u), message));

  IdentityDecoder decoder;

  const fit::result<ReaderError, ConcatenateResult> result =
      Concatenate(temp_dir.path(), kMaxDecompressedSize, &decoder);
  ASSERT_TRUE(result.is_ok());
  EXPECT_EQ(result->logs, message);
  EXPECT_FALSE(result->is_at_capacity);
  EXPECT_EQ(result->deduplicated_message_count, 1u);
  EXPECT_EQ(result->message_count, 1u);
  EXPECT_EQ(result->first_timestamp, zx::time_boot(zx::sec(15604).to_nsecs()));
  EXPECT_EQ(result->last_timestamp, zx::time_boot(zx::sec(15604).to_nsecs()));
}

TEST(ReaderTest, IsAtCapacityWhenFirstFileMissing) {
  files::ScopedTempDir temp_dir;

  EXPECT_TRUE(files::WriteFile(MakeLogFilePath(temp_dir, 1u),
                               "[15604.000][07559][07687][] INFO: line 0\n"));

  IdentityDecoder decoder;
  const fit::result<ReaderError, ConcatenateResult> result =
      Concatenate(temp_dir.path(), kMaxDecompressedSize, &decoder);
  ASSERT_TRUE(result.is_ok());
  EXPECT_TRUE(result->is_at_capacity);
}

TEST(ReaderTest, IgnoresNonNumericFiles) {
  files::ScopedTempDir temp_dir;

  EXPECT_TRUE(files::WriteFile(MakeLogFilePath(temp_dir, 1u),
                               "[15604.000][07559][07687][] INFO: line 0\n"));
  EXPECT_TRUE(files::WriteFile(files::JoinPath(temp_dir.path(), "invalid_file.log"),
                               "[99999.000][07559][07687][] INFO: invalid\n"));

  IdentityDecoder decoder;
  const fit::result<ReaderError, ConcatenateResult> result =
      Concatenate(temp_dir.path(), kMaxDecompressedSize, &decoder);
  ASSERT_TRUE(result.is_ok());
  EXPECT_EQ(result->logs, "[15604.000][07559][07687][] INFO: line 0\n");
  EXPECT_TRUE(result->is_at_capacity);
  EXPECT_EQ(result->deduplicated_message_count, 1u);
  EXPECT_EQ(result->message_count, 1u);
}

TEST(ReaderTest, ApproximateLastTimestampReturnsLatestTimestampInNewestFile) {
  files::ScopedTempDir temp_dir;

  // The newest file's messages are out of order and an older file has a later timestamp, which
  // is ignored.
  EXPECT_TRUE(files::WriteFile(MakeLogFilePath(temp_dir, 0u),
                               "[00005.000][07559][07687][] INFO: line 0\n"));
  EXPECT_TRUE(files::WriteFile(MakeLogFilePath(temp_dir, 1u),
                               "[00003.000][07559][07687][] INFO: line 1\n"
                               "[00002.000][07559][07687][] INFO: line 2\n"));

  IdentityDecoder decoder;
  EXPECT_EQ(ApproximateLastTimestamp(temp_dir.path(), &decoder),
            zx::time_boot(zx::sec(3).to_nsecs()));
}

TEST(ReaderTest, ApproximateLastTimestampSkipsNewestFileWithoutTimestamp) {
  files::ScopedTempDir temp_dir;

  EXPECT_TRUE(files::WriteFile(MakeLogFilePath(temp_dir, 0u),
                               "[00002.000][07559][07687][] INFO: line 0\n"));
  EXPECT_TRUE(files::WriteFile(MakeLogFilePath(temp_dir, 1u), "!!! NO TIMESTAMP !!!\n"));
  EXPECT_TRUE(files::WriteFile(MakeLogFilePath(temp_dir, 2u), ""));

  IdentityDecoder decoder;
  EXPECT_EQ(ApproximateLastTimestamp(temp_dir.path(), &decoder),
            zx::time_boot(zx::sec(2).to_nsecs()));
}

TEST(ReaderTest, ApproximateLastTimestampWithoutLogFiles) {
  files::ScopedTempDir temp_dir;

  IdentityDecoder decoder;
  EXPECT_EQ(ApproximateLastTimestamp(temp_dir.path(), &decoder), std::nullopt);
  EXPECT_EQ(ApproximateLastTimestamp(files::JoinPath(temp_dir.path(), "missing"), &decoder),
            std::nullopt);
}

}  // namespace
}  // namespace system_log_recorder
}  // namespace feedback_data
}  // namespace forensics
