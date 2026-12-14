// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/storage/f2fs/layout.h"

#include <cstring>

#include <gtest/gtest.h>

namespace f2fs {
namespace {

TEST(LittleEndianTest, ByteOrder) {
  // It keeps the least significant byte first regardless of the byte order of the host.
  const Le16 value16 = 0x0102;
  const Le32 value32 = 0x01020304;
  const Le64 value64 = 0x0102030405060708;
  const uint8_t bytes16[] = {0x02, 0x01};
  const uint8_t bytes32[] = {0x04, 0x03, 0x02, 0x01};
  const uint8_t bytes64[] = {0x08, 0x07, 0x06, 0x05, 0x04, 0x03, 0x02, 0x01};
  ASSERT_EQ(std::memcmp(&value16, bytes16, sizeof(bytes16)), 0);
  ASSERT_EQ(std::memcmp(&value32, bytes32, sizeof(bytes32)), 0);
  ASSERT_EQ(std::memcmp(&value64, bytes64, sizeof(bytes64)), 0);

  // It gives the integer back in the byte order of the host.
  ASSERT_EQ(value16, 0x0102);
  ASSERT_EQ(value32, 0x01020304U);
  ASSERT_EQ(value64, 0x0102030405060708UL);
  ASSERT_EQ(value16.get(), 0x0102);
  ASSERT_EQ(value32.get(), 0x01020304U);
  ASSERT_EQ(value64.get(), 0x0102030405060708UL);
}

TEST(LittleEndianTest, PackedField) {
  // A packed struct can keep it at any offset.
  struct {
    uint8_t padding;
    Le32 value;
  } __attribute__((packed)) packed;
  ASSERT_EQ(sizeof(packed), sizeof(uint8_t) + sizeof(uint32_t));

  packed.value = 0x01020304;
  const uint8_t bytes[] = {0x04, 0x03, 0x02, 0x01};
  ASSERT_EQ(std::memcmp(reinterpret_cast<uint8_t *>(&packed) + 1, bytes, sizeof(bytes)), 0);
  ASSERT_EQ(packed.value, 0x01020304U);
}

TEST(LittleEndianTest, CompoundAssignment) {
  Le16 value = 0x00f0;
  value += 0x0100;
  ASSERT_EQ(value, 0x01f0);
  value |= 0x000f;
  ASSERT_EQ(value, 0x01ff);
  value &= 0x0ff0;
  ASSERT_EQ(value, 0x01f0);

  const uint8_t bytes[] = {0xf0, 0x01};
  ASSERT_EQ(std::memcmp(&value, bytes, sizeof(bytes)), 0);
}

}  // namespace
}  // namespace f2fs
