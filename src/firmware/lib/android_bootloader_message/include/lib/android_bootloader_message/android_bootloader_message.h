// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_FIRMWARE_LIB_ANDROID_BOOTLOADER_MESSAGE_INCLUDE_LIB_ANDROID_BOOTLOADER_MESSAGE_ANDROID_BOOTLOADER_MESSAGE_H_
#define SRC_FIRMWARE_LIB_ANDROID_BOOTLOADER_MESSAGE_INCLUDE_LIB_ANDROID_BOOTLOADER_MESSAGE_ANDROID_BOOTLOADER_MESSAGE_H_

// Android bootloader message definitions.
//
// The bootloader message lives at the start of the Android `misc` partition and is used to pass
// commands between the OS, the bootloader, and recovery (e.g. "reboot into recovery with these
// arguments").
//
// The layout here must remain binary-compatible with the format defined by Android in
// https://android.googlesource.com/platform/bootable/recovery/+/refs/heads/main/bootloader_message/include/bootloader_message/bootloader_message.h
//
// This header is intentionally plain C so that it can be used from C, C++, and Rust (via bindgen).

#include <assert.h>
#include <stddef.h>
#include <stdint.h>

// `android_bootloader_message_t.command` value that requests booting into recovery. Recovery reads
// its arguments from `android_bootloader_message_t.recovery`.
#define ANDROID_BOOTLOADER_MESSAGE_COMMAND_BOOT_RECOVERY "boot-recovery"

// Bootloader message.
//
// All string fields are NUL-terminated unless they fill the entire field.
typedef struct {
  // Command for the bootloader, e.g. `ANDROID_BOOTLOADER_MESSAGE_COMMAND_BOOT_RECOVERY`.
  uint8_t command[32];

  // Status written back by the bootloader or recovery after handling `command`.
  uint8_t status[32];

  // Arguments for recovery, separated by newlines. By convention, the first line is "recovery",
  // followed by "--"-prefixed options (e.g. "recovery\n--wipe_data\n").
  uint8_t recovery[768];

  // Current stage of a multi-stage operation, e.g. "2/3". Unused by Fuchsia.
  uint8_t stage[32];

  // Reserved for future use; must be preserved.
  uint8_t reserved[1184];
} android_bootloader_message_t;

// Pin the layout to the Android definition.
static_assert(offsetof(android_bootloader_message_t, command) == 0, "");
static_assert(offsetof(android_bootloader_message_t, status) == 32, "");
static_assert(offsetof(android_bootloader_message_t, recovery) == 64, "");
static_assert(offsetof(android_bootloader_message_t, stage) == 832, "");
static_assert(offsetof(android_bootloader_message_t, reserved) == 864, "");
static_assert(sizeof(android_bootloader_message_t) == 2048, "");

// Bootloader message for devices with A/B slots.
//
// This extends `android_bootloader_message_t` to 4096 bytes. Bootloaders that implement the
// Android boot control HAL commonly store their A/B slot metadata in `slot_suffix`.
typedef struct {
  android_bootloader_message_t message;

  // A/B slot data. The format is device-specific.
  uint8_t slot_suffix[32];

  // Update channel. Unused by Fuchsia.
  uint8_t update_channel[128];

  // Reserved for future use; must be preserved.
  uint8_t reserved[1888];
} android_bootloader_message_ab_t;

// Pin the layout to the Android definition.
static_assert(offsetof(android_bootloader_message_ab_t, message) == 0, "");
static_assert(offsetof(android_bootloader_message_ab_t, slot_suffix) == 2048, "");
static_assert(offsetof(android_bootloader_message_ab_t, update_channel) == 2080, "");
static_assert(offsetof(android_bootloader_message_ab_t, reserved) == 2208, "");
static_assert(sizeof(android_bootloader_message_ab_t) == 4096, "");

#endif  // SRC_FIRMWARE_LIB_ANDROID_BOOTLOADER_MESSAGE_INCLUDE_LIB_ANDROID_BOOTLOADER_MESSAGE_ANDROID_BOOTLOADER_MESSAGE_H_
