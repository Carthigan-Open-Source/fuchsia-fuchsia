// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/android_bootloader_message/cpp/android_bootloader_message.h>

#include <cstring>

namespace android_bootloader_message {

std::optional<android_bootloader_message_t> RecoveryMessage(std::string_view option) {
  android_bootloader_message_t message = {};

  constexpr std::string_view kCommand = ANDROID_BOOTLOADER_MESSAGE_COMMAND_BOOT_RECOVERY;
  static_assert(kCommand.size() < sizeof(message.command));
  std::memcpy(message.command, kCommand.data(), kCommand.size());

  // Appends `text` to the recovery field, always leaving room for a NUL terminator.
  size_t length = 0;
  auto append = [&message, &length](std::string_view text) {
    if (text.size() >= sizeof(message.recovery) - length) {
      return false;
    }
    std::memcpy(message.recovery + length, text.data(), text.size());
    length += text.size();
    return true;
  };

  if (!append("recovery\n") || !append(option) || (!option.ends_with('\n') && !append("\n"))) {
    return std::nullopt;
  }
  return message;
}

}  // namespace android_bootloader_message
