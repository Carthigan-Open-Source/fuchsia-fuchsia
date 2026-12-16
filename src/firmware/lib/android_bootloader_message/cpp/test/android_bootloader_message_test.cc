// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/android_bootloader_message/cpp/android_bootloader_message.h>

#include <cstring>
#include <optional>
#include <string>
#include <string_view>

#include <gtest/gtest.h>

namespace android_bootloader_message {
namespace {

// The largest option that fits: "recovery\n" + option + "\n" + NUL fills the field.
constexpr size_t kMaxOptionSize =
    sizeof(android_bootloader_message_t::recovery) - std::string_view("recovery\n\n").size() - 1;

std::string_view FieldString(const uint8_t* field, size_t size) {
  const char* chars = reinterpret_cast<const char*>(field);
  return std::string_view(chars, strnlen(chars, size));
}

TEST(RecoveryMessageTest, Option) {
  std::optional message = RecoveryMessage("--fastboot");
  ASSERT_TRUE(message.has_value());

  EXPECT_EQ(FieldString(message->command, sizeof(message->command)), "boot-recovery");
  EXPECT_EQ(FieldString(message->recovery, sizeof(message->recovery)), "recovery\n--fastboot\n");
}

TEST(RecoveryMessageTest, OptionWithTrailingNewline) {
  std::optional message = RecoveryMessage("--fastboot\n");
  ASSERT_TRUE(message.has_value());

  EXPECT_EQ(FieldString(message->recovery, sizeof(message->recovery)), "recovery\n--fastboot\n");
}

TEST(RecoveryMessageTest, OtherFieldsAreZero) {
  std::optional message = RecoveryMessage("--fastboot");
  ASSERT_TRUE(message.has_value());

  for (uint8_t byte : message->status) {
    EXPECT_EQ(byte, 0);
  }
  for (uint8_t byte : message->stage) {
    EXPECT_EQ(byte, 0);
  }
  for (uint8_t byte : message->reserved) {
    EXPECT_EQ(byte, 0);
  }
}

TEST(RecoveryMessageTest, OptionFillsField) {
  const std::string option(kMaxOptionSize, 'a');
  EXPECT_TRUE(RecoveryMessage(option).has_value());
}

TEST(RecoveryMessageTest, OptionTooLong) {
  const std::string option(kMaxOptionSize + 1, 'a');
  EXPECT_FALSE(RecoveryMessage(option).has_value());
}

}  // namespace
}  // namespace android_bootloader_message
