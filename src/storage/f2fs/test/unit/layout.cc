// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/storage/f2fs/layout.h"

#include <cstring>

#include <gtest/gtest.h>

#include "src/storage/f2fs/common.h"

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

TEST(SitEntryTest, IsValid) {
  constexpr uint32_t kBlocks = kDefaultBlocksPerSegment;

  // A segment that has no valid blocks.
  SitEntry entry = {};
  entry.vblocks = ToSitVblocks(CursegType::kCursegHotData, 0);
  ASSERT_TRUE(entry.IsValid(kBlocks));

  // |valid_map| should have as many bits as the number of valid blocks. It has the bits of the
  // first block and the last one here.
  entry.valid_map[0] = 0x80;
  entry.valid_map[kSitVBlockMapSize - 1] = 0x01;
  ASSERT_FALSE(entry.IsValid(kBlocks));
  entry.vblocks = ToSitVblocks(CursegType::kCursegHotData, 2);
  ASSERT_TRUE(entry.IsValid(kBlocks));
  // The bit of the last block is not that of a segment with less blocks.
  ASSERT_FALSE(entry.IsValid(kBlocks - 1));

  // A segment whose blocks are all valid.
  std::memset(entry.valid_map, 0xff, sizeof(entry.valid_map));
  entry.vblocks = ToSitVblocks(CursegType::kCursegColdNode, kBlocks);
  ASSERT_TRUE(entry.IsValid(kBlocks));
  // It does not have more valid blocks than a segment has.
  entry.vblocks = ToSitVblocks(CursegType::kCursegColdNode, kBlocks + 1);
  ASSERT_FALSE(entry.IsValid(kBlocks));
  // |valid_map| does not have the bits for more blocks.
  entry.vblocks = ToSitVblocks(CursegType::kCursegColdNode, kBlocks);
  ASSERT_FALSE(entry.IsValid(kBlocks + 1));

  // The type should be one of the current segments.
  entry = {};
  entry.vblocks = static_cast<uint16_t>(uint32_t{kNrCursegType} << kSitVblocksShift);
  ASSERT_FALSE(entry.IsValid(kBlocks));
}

TEST(SummaryBlockTest, JournalEntryCount) {
  BlockBuffer<SummaryBlock> block;

  block->n_nats = safemath::checked_cast<uint16_t>(kNatJournalEntries);
  ASSERT_TRUE(block->HasValidNatJournal());
  block->n_nats = safemath::checked_cast<uint16_t>(kNatJournalEntries + 1);
  ASSERT_FALSE(block->HasValidNatJournal());

  block->n_sits = safemath::checked_cast<uint16_t>(kSitJournalEntries);
  ASSERT_TRUE(block->HasValidSitJournal());
  block->n_sits = safemath::checked_cast<uint16_t>(kSitJournalEntries + 1);
  ASSERT_FALSE(block->HasValidSitJournal());
}

TEST(InodeTest, MaxInlineData) {
  BlockBuffer<Node> node;
  Inode &inode = node->i;
  // An inode with inline dentries has the address entries for inline xattrs, with extra attributes
  // too.
  inode.i_inline = kExtraAttr | kInlineDentry;
  inode.i_extra_isize = 3 * sizeof(uint32_t);
  ASSERT_EQ(inode.MaxInlineData(),
            sizeof(uint32_t) * (kAddrsPerInode - 3 - kInlineXattrAddrs - kInlineStartOffset));
}

}  // namespace
}  // namespace f2fs
