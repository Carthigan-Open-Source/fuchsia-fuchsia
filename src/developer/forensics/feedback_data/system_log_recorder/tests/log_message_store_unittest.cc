// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/forensics/feedback_data/system_log_recorder/log_message_store.h"

#include <lib/inspect/cpp/vmo/types.h>
#include <lib/syslog/cpp/log_level.h>

#include <cstddef>
#include <memory>
#include <optional>
#include <string>
#include <vector>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/developer/forensics/feedback_data/constants.h"
#include "src/developer/forensics/feedback_data/system_log_recorder/encoding/identity_encoder.h"
#include "src/developer/forensics/testing/log_message.h"
#include "src/developer/forensics/utils/log_format.h"
#include "src/developer/forensics/utils/redact/redactor.h"
#include "src/lib/fxl/strings/string_printf.h"

namespace forensics {
namespace feedback_data {
namespace system_log_recorder {
namespace {

using ConsumeResult = LogMessageStore::ConsumeResult;

::fpromise::result<fuchsia_logger::LogMessage, std::string> BuildLogMessage(
    const int32_t severity, const std::string& text,
    const zx::duration timestamp_offset = zx::duration(0),
    const std::vector<std::string>& tags = {}) {
  return ::fpromise::ok(forensics::BuildLogMessage(severity, text, timestamp_offset, tags));
}

// Only change "X" for one character. i.e. X -> 12 is not allowed.
const StorageSize kMaxLogLineSize =
    StorageSize::Bytes(Format(BuildLogMessage(FUCHSIA_LOG_INFO, "line X").value()).size());
const StorageSize kRepeatedFormatStrSize =
    StorageSize::Bytes(std::string("!!! MESSAGE REPEATED X MORE TIMES !!!\n").size());
// We set the block size to an arbitrary large numbers for test cases where the block logic does
// not matter.
const StorageSize kVeryLargeBlockSize = kMaxLogLineSize * 100;

class LogMessageStoreTest : public ::testing::Test {
 public:
  LogMessageStoreTest() : redactor_(inspect::BoolProperty{}) {}

  RedactorBase* GetIdentityRedactor() { return &redactor_; }

 private:
  IdentityRedactor redactor_;
};

std::unique_ptr<Encoder> MakeIdentityEncoder() {
  return std::unique_ptr<Encoder>(new IdentityEncoder());
}

class SimpleRedactor : public RedactorBase {
 public:
  explicit SimpleRedactor(const bool count_calls)
      : RedactorBase(inspect::BoolProperty()), count_calls_(count_calls) {}

  std::string& Redact(std::string& text) override {
    text = (count_calls_) ? fxl::StringPrintf("R: %d", ++num_calls_) : "R";
    return text;
  }

  std::string& RedactJson(std::string& text) override { return Redact(text); }

  std::string UnredactedCanary() const override { return ""; }
  std::string RedactedCanary() const override { return ""; }

 private:
  bool count_calls_;
  int num_calls_{0};
};

TEST_F(LogMessageStoreTest, UnlimitedMessages) {
  // Set the block to hold 10 log messages while the buffer holds 1 log message (but the buffer
  // limits should be ignored because the component has just started up).
  LogMessageStore store(kMaxLogLineSize * 10, kMaxLogLineSize, GetIdentityRedactor(),
                        MakeIdentityEncoder(), /*ignore_before_timestamp=*/std::nullopt);

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 2")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 2")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 2")));

  const ConsumeResult result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 0
!!! MESSAGE REPEATED 2 MORE TIMES !!!
[15604.000][07559][07687][] INFO: line 1
!!! MESSAGE REPEATED 2 MORE TIMES !!!
[15604.000][07559][07687][] INFO: line 2
!!! MESSAGE REPEATED 2 MORE TIMES !!!
)");

  EXPECT_FALSE(result.end_of_block);
}

TEST_F(LogMessageStoreTest, AppliesRedaction) {
  // Set the block to hold 10 log messages while the buffer holds 1 log message (but the buffer
  // limits should be ignored because the component has just started up).
  SimpleRedactor redactor(/*count_calls=*/true);
  LogMessageStore store(kMaxLogLineSize * 10, kMaxLogLineSize, &redactor, MakeIdentityEncoder(),
                        /*ignore_before_timestamp=*/std::nullopt);

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 2")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 2")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 2")));

  const ConsumeResult result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: R: 1
[15604.000][07559][07687][] INFO: R: 2
[15604.000][07559][07687][] INFO: R: 3
[15604.000][07559][07687][] INFO: R: 4
[15604.000][07559][07687][] INFO: R: 5
[15604.000][07559][07687][] INFO: R: 6
[15604.000][07559][07687][] INFO: R: 7
[15604.000][07559][07687][] INFO: R: 8
[15604.000][07559][07687][] INFO: R: 9
)");

  EXPECT_FALSE(result.end_of_block);
}

TEST_F(LogMessageStoreTest, AppliesRedactionToTags) {
  SimpleRedactor redactor(/*count_calls=*/false);
  LogMessageStore store(kMaxLogLineSize * 10, kMaxLogLineSize, &redactor, MakeIdentityEncoder(),
                        /*ignore_before_timestamp=*/std::nullopt);

  EXPECT_TRUE(
      store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0", zx::duration(0), {"tag1", "tag2"})));
  EXPECT_EQ(store.Consume().log, R"([15604.000][07559][07687][R, R] INFO: R
)");
}

TEST_F(LogMessageStoreTest, RedactionCompressed) {
  // Set the block to hold 10 log messages while the buffer holds 1 log message (but the buffer
  // limits should be ignored because the component has just started up).
  SimpleRedactor redactor(/*count_calls=*/false);
  LogMessageStore store(kMaxLogLineSize * 10, kMaxLogLineSize, &redactor, MakeIdentityEncoder(),
                        /*ignore_before_timestamp=*/std::nullopt);

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 2")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 2")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 2")));

  const ConsumeResult result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: R
!!! MESSAGE REPEATED 8 MORE TIMES !!!
)");

  EXPECT_FALSE(result.end_of_block);
}

TEST_F(LogMessageStoreTest, VerifyBlock) {
  // Set the block to hold 2 log messages while the buffer holds 1 log message.
  LogMessageStore store(kMaxLogLineSize * 2, kMaxLogLineSize, GetIdentityRedactor(),
                        MakeIdentityEncoder(), /*ignore_before_timestamp=*/std::nullopt);
  store.TurnOnRateLimiting();
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));

  ConsumeResult result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 0
)");
  EXPECT_FALSE(result.end_of_block);

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));

  result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 1
)");
  EXPECT_TRUE(result.end_of_block);

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 2")));

  result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 2
)");
  EXPECT_FALSE(result.end_of_block);

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 3")));

  result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 3
)");
  EXPECT_TRUE(result.end_of_block);
}

TEST_F(LogMessageStoreTest, AddAndConsume) {
  // Set up the store to hold 2 log lines.
  LogMessageStore store(kVeryLargeBlockSize, kMaxLogLineSize * 2, GetIdentityRedactor(),
                        MakeIdentityEncoder(), /*ignore_before_timestamp=*/std::nullopt);
  store.TurnOnRateLimiting();

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));

  ConsumeResult result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 0
[15604.000][07559][07687][] INFO: line 1
)");
  EXPECT_FALSE(result.end_of_block);

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 2")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 3")));

  result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 2
[15604.000][07559][07687][] INFO: line 3
)");
  EXPECT_FALSE(result.end_of_block);
}

TEST_F(LogMessageStoreTest, DropsCorrectly) {
  // Set up the store to hold 2 log lines to test that the subsequent 3 are dropped.
  LogMessageStore store(kVeryLargeBlockSize, kMaxLogLineSize * 2, GetIdentityRedactor(),
                        MakeIdentityEncoder(), /*ignore_before_timestamp=*/std::nullopt);
  store.TurnOnRateLimiting();

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));
  EXPECT_FALSE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 2")));
  EXPECT_FALSE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 3")));
  EXPECT_FALSE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 4")));

  const ConsumeResult result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 0
[15604.000][07559][07687][] INFO: line 1
!!! DROPPED 3 MESSAGES !!!
)");
  EXPECT_FALSE(result.end_of_block);
}

TEST_F(LogMessageStoreTest, DropsSubsequentShorterMessages) {
  // Even though the store could hold 2 log lines, all the lines after the first one will be
  // dropped because the second log message is very long.
  LogMessageStore store(kVeryLargeBlockSize, kMaxLogLineSize * 2, GetIdentityRedactor(),
                        MakeIdentityEncoder(), /*ignore_before_timestamp=*/std::nullopt);
  store.TurnOnRateLimiting();

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_FALSE(store.Add(BuildLogMessage(
      FUCHSIA_LOG_INFO,
      "This is a very big message that will not fit so it should not be displayed!")));
  EXPECT_FALSE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 2")));
  EXPECT_FALSE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 3")));
  EXPECT_FALSE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 4")));

  const ConsumeResult result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 0
!!! DROPPED 4 MESSAGES !!!
)");
  EXPECT_FALSE(result.end_of_block);
}

TEST_F(LogMessageStoreTest, VerifyRepetitionMessage_AtConsume) {
  // Set up the store to hold 2 log line. With three repeated messages, the last two messages
  // should get reduced to a single repeated message.
  LogMessageStore store(kVeryLargeBlockSize, kMaxLogLineSize, GetIdentityRedactor(),
                        MakeIdentityEncoder(), /*ignore_before_timestamp=*/std::nullopt);
  store.TurnOnRateLimiting();

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));

  const ConsumeResult result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 0
!!! MESSAGE REPEATED 2 MORE TIMES !!!
)");
  EXPECT_FALSE(result.end_of_block);
}

TEST_F(LogMessageStoreTest, VerifyRepetition_DoNotResetRepeatedWarningOnConsume) {
  // Test that we only write repeated warning messages when repeated messages span over 2 buffers.
  // Block capacity: very large (unlimited for this example)
  // Buffer capacity: 1 log message
  //
  // __________________
  // |input   |output |
  // |________|_______| _
  // |line 0  |line 0 |  |
  // |line 0  |x2     |  |---- Consume 1
  // |line 0  |       |  |
  // |________|_______| _|
  // |line 0  |x2     |  |
  // |line 0  |       |  |---- Consume 2
  // |________|_______| _|
  //
  // Note: xN = last message repeated N times
  LogMessageStore store(kVeryLargeBlockSize, kMaxLogLineSize, GetIdentityRedactor(),
                        MakeIdentityEncoder(), /*ignore_before_timestamp=*/std::nullopt);
  store.TurnOnRateLimiting();

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));

  ConsumeResult result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 0
!!! MESSAGE REPEATED 2 MORE TIMES !!!
)");
  EXPECT_FALSE(result.end_of_block);

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));

  result = store.Consume();
  EXPECT_EQ(result.log, R"(!!! MESSAGE REPEATED 2 MORE TIMES !!!
)");
  EXPECT_FALSE(result.end_of_block);
}

TEST_F(LogMessageStoreTest, VerifyRepetition_ResetRepeatedWarningOnConsume) {
  // Test that the first log of a block should not be a repeated warning message.
  // Block capacity: 1 log message
  // Buffer capacity: 1 log message
  //
  // __________________
  // |input   |output |
  // |________|_______| _
  // |line 0  |line 0 |  |
  // |line 0  |x2     |  |---- Consume 1
  // |line 0  |       |  |
  // |________|_______| _|
  // |  End of Block  |
  // |----------------| _
  // |line 0  |line 0 |  |
  // |line 0  |x1     |  |---- Consume 2
  // |________|_______| _|
  // |  End of Block  |
  // -----------------
  // Note: xN = last message repeated N times
  LogMessageStore store(kMaxLogLineSize, kMaxLogLineSize, GetIdentityRedactor(),
                        MakeIdentityEncoder(), /*ignore_before_timestamp=*/std::nullopt);
  store.TurnOnRateLimiting();

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));

  ConsumeResult result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 0
!!! MESSAGE REPEATED 2 MORE TIMES !!!
)");

  EXPECT_TRUE(result.end_of_block);

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));

  result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 0
!!! MESSAGE REPEATED 1 MORE TIME !!!
)");

  EXPECT_TRUE(result.end_of_block);
}

TEST_F(LogMessageStoreTest, VerifyRepetition_LimitRepetitionBuffers) {
  // Test that repeated messages do not extend over more than kMaxRepeatedBuffers.
  // Block capacity: 2 * kMaxRepeatedBuffer log message (test only uses one block)
  // Buffer capacity: 2 log messages
  // __________________
  // |input   |output |
  // |________|_______| _
  // |line 0  |line 0 |  |
  // |line 0  |x1     |  |---- Consume 1 time
  // |________|_______| _|
  // |line 0  |x1     |  |
  // |        |       |  |---- Consume (kMaxRepeatedBuffers - 1) times
  // |________|_______| _|
  // |line 0  |       |  |
  // |        |       |  |---- Consume kMaxRepeatedBuffers times
  // |________|_______| _|
  // |line 1  |xRep   |  |
  // |        |line 1 |  |---- Consume 1 time
  // |________|_______| _|
  //
  // Note: xN = last message repeated N times, Rep = kMaxRepeatedBuffers.
  LogMessageStore store(2 * kMaxRepeatedBuffers * kMaxLogLineSize, 2 * kMaxLogLineSize,
                        GetIdentityRedactor(), MakeIdentityEncoder(),
                        /*ignore_before_timestamp=*/std::nullopt);
  store.TurnOnRateLimiting();

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));

  EXPECT_EQ(store.Consume().log, R"([15604.000][07559][07687][] INFO: line 0
!!! MESSAGE REPEATED 1 MORE TIME !!!
)");

  for (size_t i = 1; i < kMaxRepeatedBuffers; i++) {
    EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
    EXPECT_EQ(store.Consume().log, R"(!!! MESSAGE REPEATED 1 MORE TIME !!!
)");
  }

  for (size_t i = 0; i < kMaxRepeatedBuffers; i++) {
    EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
    EXPECT_EQ(store.Consume().log, "");
  }

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));
  const ConsumeResult result = store.Consume();
  EXPECT_EQ(result.log, "!!! MESSAGE REPEATED " + std::to_string(kMaxRepeatedBuffers) +
                            " MORE TIMES !!!\n" + "[15604.000][07559][07687][] INFO: line 1\n");

  EXPECT_FALSE(result.end_of_block);
}

TEST_F(LogMessageStoreTest, VerifyRepetitionMessage_WhenMessageChanges) {
  // Set up the store to hold 3 log line. Verify that a repetition message appears after input
  // repetition and before the input change.
  LogMessageStore store(kVeryLargeBlockSize, kMaxLogLineSize * 2 + kRepeatedFormatStrSize,
                        GetIdentityRedactor(), MakeIdentityEncoder(),
                        /*ignore_before_timestamp=*/std::nullopt);
  store.TurnOnRateLimiting();

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));

  const ConsumeResult result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 0
!!! MESSAGE REPEATED 1 MORE TIME !!!
[15604.000][07559][07687][] INFO: line 1
)");
  EXPECT_FALSE(result.end_of_block);
}

TEST_F(LogMessageStoreTest, VerifyRepetitionMessage_WhenSeverityChanges) {
  // Set up the store to hold 3 log line. Verify that a repetition message appears after input
  // repetition and before the input severity change.
  LogMessageStore store(kVeryLargeBlockSize, kMaxLogLineSize * 2 + kRepeatedFormatStrSize,
                        GetIdentityRedactor(), MakeIdentityEncoder(),
                        /*ignore_before_timestamp=*/std::nullopt);
  store.TurnOnRateLimiting();

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_WARNING, "line 0")));

  const ConsumeResult result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 0
!!! MESSAGE REPEATED 1 MORE TIME !!!
[15604.000][07559][07687][] WARN: line 0
)");
  EXPECT_FALSE(result.end_of_block);
}

TEST_F(LogMessageStoreTest, VerifyRepetitionMessage_WhenTagsChange) {
  // Set up the store to hold 4 log lines. Verify that a repetition message appears after
  // input repetition and before the input change.
  LogMessageStore store(kVeryLargeBlockSize, kMaxLogLineSize * 3 + kRepeatedFormatStrSize,
                        GetIdentityRedactor(), MakeIdentityEncoder(),
                        /*ignore_before_timestamp=*/std::nullopt);
  store.TurnOnRateLimiting();

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0", zx::duration(0), {"tag1"})));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0", zx::duration(0), {"tag1"})));
  EXPECT_TRUE(
      store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0", zx::duration(0), {"tag1", "tag2"})));

  const ConsumeResult result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][tag1] INFO: line 0
!!! MESSAGE REPEATED 1 MORE TIME !!!
[15604.000][07559][07687][tag1, tag2] INFO: line 0
)");
  EXPECT_FALSE(result.end_of_block);
}

TEST_F(LogMessageStoreTest, VerifyDroppedRepeatedMessage_OnBufferFull) {
  // Set up the store to hold 1 log line. Verify that repeated messages that occur after the
  // buffer is full get dropped.
  LogMessageStore store(kVeryLargeBlockSize, kMaxLogLineSize * 1, GetIdentityRedactor(),
                        MakeIdentityEncoder(), /*ignore_before_timestamp=*/std::nullopt);
  store.TurnOnRateLimiting();

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_FALSE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));
  EXPECT_FALSE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));

  const ConsumeResult result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 0
!!! DROPPED 2 MESSAGES !!!
)");
  EXPECT_FALSE(result.end_of_block);
}

TEST_F(LogMessageStoreTest, VerifyNoRepeatMessage_AfterFirstConsume) {
  // Set up the store to hold 1 log line. Verify that there is no repeat message right after
  // dropping messages.
  LogMessageStore store(kVeryLargeBlockSize, kMaxLogLineSize * 1, GetIdentityRedactor(),
                        MakeIdentityEncoder(), /*ignore_before_timestamp=*/std::nullopt);
  store.TurnOnRateLimiting();

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_FALSE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));

  ConsumeResult result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 0
!!! DROPPED 1 MESSAGES !!!
)");
  EXPECT_FALSE(result.end_of_block);

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));

  result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 1
)");
  EXPECT_FALSE(result.end_of_block);
}

TEST_F(LogMessageStoreTest, VerifyRepeatMessage_AfterFirstConsume) {
  // Set up the store to hold 3 log lines. Verify that there can be a repeat message after
  // consume, when no messages were dropped.
  LogMessageStore store(kVeryLargeBlockSize, kMaxLogLineSize * 3, GetIdentityRedactor(),
                        MakeIdentityEncoder(), /*ignore_before_timestamp=*/std::nullopt);
  store.TurnOnRateLimiting();

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));

  ConsumeResult result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 0
!!! MESSAGE REPEATED 1 MORE TIME !!!
[15604.000][07559][07687][] INFO: line 1
)");
  EXPECT_FALSE(result.end_of_block);

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));

  result = store.Consume();
  EXPECT_EQ(result.log, R"(!!! MESSAGE REPEATED 1 MORE TIME !!!
)");
  EXPECT_FALSE(result.end_of_block);
}

TEST_F(LogMessageStoreTest, VerifyRepeatedAndDropped) {
  // Set up the store to hold 2 log lines. Verify that we can have the repeated message, and then
  // the dropped message.
  LogMessageStore store(kVeryLargeBlockSize, kMaxLogLineSize * 2, GetIdentityRedactor(),
                        MakeIdentityEncoder(), /*ignore_before_timestamp=*/std::nullopt);
  store.TurnOnRateLimiting();

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_FALSE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));

  ConsumeResult result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 0
!!! MESSAGE REPEATED 1 MORE TIME !!!
!!! DROPPED 1 MESSAGES !!!
)");
  EXPECT_FALSE(result.end_of_block);

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));

  result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 1
)");
  EXPECT_FALSE(result.end_of_block);
}

TEST_F(LogMessageStoreTest, VerifyNoRepeatMessage_TimeOrdering) {
  // Set up the store to hold 2 log line. Verify time ordering: a message cannot be counted as
  // repeated if it's in between messages, even if those messages get dropped.
  LogMessageStore store(kVeryLargeBlockSize, kMaxLogLineSize * 2, GetIdentityRedactor(),
                        MakeIdentityEncoder(), /*ignore_before_timestamp=*/std::nullopt);
  store.TurnOnRateLimiting();

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_FALSE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1 overflow msg")));
  EXPECT_FALSE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1 overflow msg")));
  EXPECT_FALSE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_FALSE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_FALSE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));

  ConsumeResult result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 0
!!! DROPPED 5 MESSAGES !!!
)");
  EXPECT_FALSE(result.end_of_block);

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));

  result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 0
)");
  EXPECT_FALSE(result.end_of_block);
}

TEST_F(LogMessageStoreTest, VerifyAppendToEnd) {
  // Set up the store to hold 2 log line. Verify time ordering: a message cannot be counted as
  // repeated if it's in between messages, even if those messages get dropped.
  LogMessageStore store(kVeryLargeBlockSize, kMaxLogLineSize * 2, GetIdentityRedactor(),
                        MakeIdentityEncoder(), /*ignore_before_timestamp=*/std::nullopt);
  store.TurnOnRateLimiting();

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_FALSE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1 overflow msg")));
  EXPECT_FALSE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1 overflow msg")));
  EXPECT_FALSE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_FALSE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  store.AppendToEnd("DONE\n");

  ConsumeResult result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 0
!!! MESSAGE REPEATED 1 MORE TIME !!!
!!! DROPPED 4 MESSAGES !!!
DONE
)");
  EXPECT_FALSE(result.end_of_block);

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));

  result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 0
)");
  EXPECT_FALSE(result.end_of_block);
}

TEST_F(LogMessageStoreTest, VerifyNoRepeatWarningAfter_AppendToEnd) {
  // Set up the store to hold 2 log line. Verify time ordering: a message cannot be counted as
  // repeated if it's in between messages, even if those messages get dropped.
  LogMessageStore store(kVeryLargeBlockSize, kMaxLogLineSize * 2, GetIdentityRedactor(),
                        MakeIdentityEncoder(), /*ignore_before_timestamp=*/std::nullopt);
  store.TurnOnRateLimiting();

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  store.AppendToEnd("DONE\n");

  ConsumeResult result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 0
!!! MESSAGE REPEATED 1 MORE TIME !!!
DONE
)");
  EXPECT_FALSE(result.end_of_block);

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));

  result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 0
)");
  EXPECT_FALSE(result.end_of_block);
}

TEST_F(LogMessageStoreTest, ResetClearsBuffer) {
  LogMessageStore store(kVeryLargeBlockSize, kMaxLogLineSize * 10, GetIdentityRedactor(),
                        MakeIdentityEncoder(), /*ignore_before_timestamp=*/std::nullopt);

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 2")));

  store.Reset();

  const ConsumeResult result = store.Consume();
  EXPECT_TRUE(result.log.empty());
  EXPECT_FALSE(result.end_of_block);

  // After reset, new messages can be added and consumed normally.
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 3")));
  const ConsumeResult next_result = store.Consume();
  EXPECT_FALSE(next_result.log.empty());
}

TEST_F(LogMessageStoreTest, IgnoresMessagesAtOrBeforeTimestamp) {
  const zx::time_boot kIgnoreBeforeTimestamp = kLogMessageBaseTimestamp + zx::sec(1);
  SimpleRedactor redactor(/*count_calls=*/true);
  LogMessageStore store(kVeryLargeBlockSize, kMaxLogLineSize * 10, &redactor, MakeIdentityEncoder(),
                        kIgnoreBeforeTimestamp);

  // Messages with timestamp <= kIgnoreBeforeTimestamp should be ignored without invoking the
  // redactor or affecting repeat tracking.
  EXPECT_FALSE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0", zx::sec(0))));
  EXPECT_FALSE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "R: 1", zx::sec(1))));

  // Messages with timestamp > kIgnoreBeforeTimestamp are added, including messages arriving out of
  // order relative to each other as long as their timestamps are > kIgnoreBeforeTimestamp.
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 3", zx::sec(3))));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 2", zx::sec(2))));

  const ConsumeResult result = store.Consume();
  EXPECT_EQ(result.log, R"([15607.000][07559][07687][] INFO: R: 1
[15606.000][07559][07687][] INFO: R: 2
)");
}

TEST_F(LogMessageStoreTest, ResetClearsIgnoreBeforeTimestamp) {
  const zx::time_boot kIgnoreBeforeTimestamp = kLogMessageBaseTimestamp + zx::sec(1);
  LogMessageStore store(kVeryLargeBlockSize, kMaxLogLineSize * 10, GetIdentityRedactor(),
                        MakeIdentityEncoder(), kIgnoreBeforeTimestamp);

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 2", zx::sec(2))));
  EXPECT_FALSE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0", zx::sec(0))));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 2", zx::sec(2))));
  EXPECT_EQ(store.Consume().log, R"([15606.000][07559][07687][] INFO: line 2
!!! MESSAGE REPEATED 1 MORE TIME !!!
)");

  store.Reset();

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0", zx::sec(0))));
  const ConsumeResult result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 0
)");
}

TEST_F(LogMessageStoreTest, InsertRawMessage) {
  LogMessageStore store(kVeryLargeBlockSize, kMaxLogLineSize * 10, GetIdentityRedactor(),
                        MakeIdentityEncoder(), /*ignore_before_timestamp=*/std::nullopt);

  store.InsertRawMessage("START\n");
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  store.AppendToEnd("END\n");

  const ConsumeResult result = store.Consume();
  EXPECT_EQ(result.log, R"(START
[15604.000][07559][07687][] INFO: line 0
END
)");
}

TEST_F(LogMessageStoreTest, InsertRawMessageResetsRepeatTracking) {
  LogMessageStore store(kVeryLargeBlockSize, kMaxLogLineSize * 10, GetIdentityRedactor(),
                        MakeIdentityEncoder(), /*ignore_before_timestamp=*/std::nullopt);

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  store.InsertRawMessage("RAW\n");
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));

  // The pending repeated warning is flushed before the raw message and the message after the raw
  // message isn't treated as a repeat.
  const ConsumeResult result = store.Consume();
  EXPECT_EQ(result.log, R"([15604.000][07559][07687][] INFO: line 0
!!! MESSAGE REPEATED 2 MORE TIMES !!!
RAW
[15604.000][07559][07687][] INFO: line 0
)");
}

class RecordingEncoder : public Encoder {
 public:
  RecordingEncoder(std::optional<size_t> max_encode_size, size_t fixed_output_size)
      : max_encode_size_(max_encode_size), fixed_output_size_(fixed_output_size) {}

  EncodingVersion GetEncodingVersion() const override { return EncodingVersion::kForTesting; }
  std::optional<size_t> MaxEncodeSize() const override { return max_encode_size_; }

  std::string Encode(const std::string& msg) override {
    inputs_.push_back(msg);
    if (fixed_output_size_ > 0) {
      return std::string(fixed_output_size_, 'x');
    }
    return msg;
  }

  void Reset() override {}

  const std::vector<std::string>& inputs() const { return inputs_; }

 private:
  std::optional<size_t> max_encode_size_;
  size_t fixed_output_size_;
  std::vector<std::string> inputs_;
};

TEST_F(LogMessageStoreTest, BatchesMessagesIntoSingleEncodeCallOnConsume) {
  auto encoder = std::make_unique<RecordingEncoder>(std::nullopt, 0);
  RecordingEncoder* encoder_ptr = encoder.get();
  LogMessageStore store(kVeryLargeBlockSize, kMaxLogLineSize * 10, GetIdentityRedactor(),
                        std::move(encoder), /*ignore_before_timestamp=*/std::nullopt);
  store.TurnOnRateLimiting();

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));
  EXPECT_TRUE(encoder_ptr->inputs().empty());

  const ConsumeResult result = store.Consume();
  const std::string expected = R"([15604.000][07559][07687][] INFO: line 0
!!! MESSAGE REPEATED 1 MORE TIME !!!
[15604.000][07559][07687][] INFO: line 1
)";
  EXPECT_EQ(result.log, expected);
  EXPECT_THAT(encoder_ptr->inputs(), ::testing::ElementsAre(expected));
}

TEST_F(LogMessageStoreTest, FlushesPendingBeforeExceedingMaxEncodeSize) {
  const size_t max_encode_size = (kMaxLogLineSize * 2).ToBytes();
  auto encoder = std::make_unique<RecordingEncoder>(max_encode_size, 0);
  RecordingEncoder* encoder_ptr = encoder.get();
  LogMessageStore store(kVeryLargeBlockSize, kMaxLogLineSize, GetIdentityRedactor(),
                        std::move(encoder), /*ignore_before_timestamp=*/std::nullopt);

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 2")));

  const ConsumeResult result = store.Consume();
  const std::string first_chunk = R"([15604.000][07559][07687][] INFO: line 0
[15604.000][07559][07687][] INFO: line 1
)";
  const std::string second_chunk = "[15604.000][07559][07687][] INFO: line 2\n";
  EXPECT_EQ(result.log, first_chunk + second_chunk);
  EXPECT_THAT(encoder_ptr->inputs(), ::testing::ElementsAre(first_chunk, second_chunk));
}

TEST_F(LogMessageStoreTest, RateLimitUsesEncodedSizeWhenBatching) {
  const size_t encoded_chunk_size = 4;
  auto encoder = std::make_unique<RecordingEncoder>(std::nullopt, encoded_chunk_size);
  LogMessageStore store(kVeryLargeBlockSize, kMaxLogLineSize * 2, GetIdentityRedactor(),
                        std::move(encoder), /*ignore_before_timestamp=*/std::nullopt);
  store.TurnOnRateLimiting();

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 2")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 3")));

  const ConsumeResult result = store.Consume();
  // Two lines fit in the initial 2-line buffer; line 2 triggers a flush (leaving 2*line - 4), so
  // line 3 triggers a second flush, and Consume() flushes line 3 itself.
  EXPECT_EQ(result.log.size(), encoded_chunk_size * 3);
}

TEST_F(LogMessageStoreTest, ResetDiscardsPendingMessagesBeforeEncoding) {
  auto encoder = std::make_unique<RecordingEncoder>(std::nullopt, 0);
  RecordingEncoder* encoder_ptr = encoder.get();
  LogMessageStore store(kVeryLargeBlockSize, kMaxLogLineSize * 10, GetIdentityRedactor(),
                        std::move(encoder), /*ignore_before_timestamp=*/std::nullopt);

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));
  store.Reset();

  const ConsumeResult result = store.Consume();
  EXPECT_TRUE(result.log.empty());
  EXPECT_TRUE(encoder_ptr->inputs().empty());
}

TEST_F(LogMessageStoreTest, EncodesMessagesAtOrAboveMaxEncodeSizeDirectly) {
  const size_t max_encode_size = (kMaxLogLineSize * 2).ToBytes();
  auto encoder = std::make_unique<RecordingEncoder>(max_encode_size, 0);
  RecordingEncoder* encoder_ptr = encoder.get();
  LogMessageStore store(kVeryLargeBlockSize, kMaxLogLineSize * 10, GetIdentityRedactor(),
                        std::move(encoder), /*ignore_before_timestamp=*/std::nullopt);

  const std::string line_0 = "[15604.000][07559][07687][] INFO: line 0\n";
  const std::string exact_text(std::string("line X").size() + kMaxLogLineSize.ToBytes(), 'a');
  const std::string exact_line = Format(BuildLogMessage(FUCHSIA_LOG_INFO, exact_text).value());
  ASSERT_EQ(exact_line.size(), max_encode_size);
  const std::string oversized_text(exact_text.size() + 1, 'b');
  const std::string oversized_line =
      Format(BuildLogMessage(FUCHSIA_LOG_INFO, oversized_text).value());
  ASSERT_GT(oversized_line.size(), max_encode_size);
  const std::string line_1 = "[15604.000][07559][07687][] INFO: line 1\n";

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, exact_text)));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, oversized_text)));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));
  EXPECT_THAT(encoder_ptr->inputs(), ::testing::ElementsAre(line_0, exact_line, oversized_line));

  const ConsumeResult result = store.Consume();
  EXPECT_EQ(result.log, line_0 + exact_line + oversized_line + line_1);
  EXPECT_THAT(encoder_ptr->inputs(),
              ::testing::ElementsAre(line_0, exact_line, oversized_line, line_1));
}

TEST_F(LogMessageStoreTest, RateLimitDropsMessageWhenFlushedBatchExpands) {
  const size_t expanded_chunk_size = (kMaxLogLineSize * 3).ToBytes();
  auto encoder = std::make_unique<RecordingEncoder>(std::nullopt, expanded_chunk_size);
  RecordingEncoder* encoder_ptr = encoder.get();
  LogMessageStore store(kVeryLargeBlockSize, kMaxLogLineSize * 2, GetIdentityRedactor(),
                        std::move(encoder), /*ignore_before_timestamp=*/std::nullopt);
  store.TurnOnRateLimiting();

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));
  EXPECT_FALSE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 2")));

  const ConsumeResult result = store.Consume();
  const std::string first_chunk = R"([15604.000][07559][07687][] INFO: line 0
[15604.000][07559][07687][] INFO: line 1
)";
  EXPECT_EQ(result.log.size(), expanded_chunk_size * 2);
  EXPECT_THAT(encoder_ptr->inputs(),
              ::testing::ElementsAre(first_chunk, "!!! DROPPED 1 MESSAGES !!!\n"));
}

TEST_F(LogMessageStoreTest, BatchesInsertRawMessageAndAppendToEndWithAdjacentLines) {
  auto encoder = std::make_unique<RecordingEncoder>(std::nullopt, 0);
  RecordingEncoder* encoder_ptr = encoder.get();
  LogMessageStore store(kVeryLargeBlockSize, kMaxLogLineSize * 10, GetIdentityRedactor(),
                        std::move(encoder), /*ignore_before_timestamp=*/std::nullopt);

  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 0")));
  store.InsertRawMessage("raw line\n");
  EXPECT_TRUE(store.Add(BuildLogMessage(FUCHSIA_LOG_INFO, "line 1")));
  store.AppendToEnd("end line\n");
  EXPECT_TRUE(encoder_ptr->inputs().empty());

  const ConsumeResult result = store.Consume();
  const std::string expected = R"([15604.000][07559][07687][] INFO: line 0
raw line
[15604.000][07559][07687][] INFO: line 1
end line
)";
  EXPECT_EQ(result.log, expected);
  EXPECT_THAT(encoder_ptr->inputs(), ::testing::ElementsAre(expected));
}

}  // namespace
}  // namespace system_log_recorder
}  // namespace feedback_data
}  // namespace forensics
