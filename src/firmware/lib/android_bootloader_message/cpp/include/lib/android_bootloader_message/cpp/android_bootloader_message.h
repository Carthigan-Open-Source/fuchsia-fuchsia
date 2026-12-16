// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_FIRMWARE_LIB_ANDROID_BOOTLOADER_MESSAGE_CPP_INCLUDE_LIB_ANDROID_BOOTLOADER_MESSAGE_CPP_ANDROID_BOOTLOADER_MESSAGE_H_
#define SRC_FIRMWARE_LIB_ANDROID_BOOTLOADER_MESSAGE_CPP_INCLUDE_LIB_ANDROID_BOOTLOADER_MESSAGE_CPP_ANDROID_BOOTLOADER_MESSAGE_H_

#include <lib/android_bootloader_message/android_bootloader_message.h>

#include <optional>
#include <string_view>

namespace android_bootloader_message {

// Returns a bootloader message that boots into recovery with the given recovery `option`, e.g.
// "--wipe_data". A newline is appended to `option` if it doesn't already end with one.
//
// Returns std::nullopt if the option doesn't fit in the message.
std::optional<android_bootloader_message_t> RecoveryMessage(std::string_view option);

}  // namespace android_bootloader_message

#endif  // SRC_FIRMWARE_LIB_ANDROID_BOOTLOADER_MESSAGE_CPP_INCLUDE_LIB_ANDROID_BOOTLOADER_MESSAGE_CPP_ANDROID_BOOTLOADER_MESSAGE_H_
