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

TEST(InodeLayoutTest, Sizes) {
  // An inode without extra attributes and inline xattrs.
  constexpr InodeLayout kPlain(0, 0);
  EXPECT_EQ(kPlain.FirstAddrIndex(), 0U);
  EXPECT_EQ(kPlain.AddrsPerInode(), size_t{kAddrsPerInode});
  EXPECT_EQ(kPlain.InlineDataOffset(), offsetof(Inode, i_addr) + sizeof(uint32_t));
  EXPECT_EQ(kPlain.MaxInlineData(), sizeof(uint32_t) * (kAddrsPerInode - 1));

  // Extra attributes move the first block address, and inline xattrs take the last ones.
  constexpr size_t kExtraSize = 2 * sizeof(uint32_t);
  constexpr InodeLayout kLayout(kExtraSize, kInlineXattrAddrs);
  EXPECT_EQ(kLayout.ExtraISize(), kExtraSize);
  EXPECT_EQ(kLayout.InlineXattrAddrs(), size_t{kInlineXattrAddrs});
  EXPECT_EQ(kLayout.FirstAddrIndex(), 2U);
  EXPECT_EQ(kLayout.AddrsPerInode(), size_t{kAddrsPerInode} - 2 - kInlineXattrAddrs);
  EXPECT_EQ(kLayout.InlineDataOffset(), kPlain.InlineDataOffset() + kExtraSize);
  EXPECT_EQ(kLayout.MaxInlineData(), sizeof(uint32_t) * (kLayout.AddrsPerInode() - 1));

  // The inline area has room for a bit, DirEntry and a name slot of each inline dentry.
  const size_t dentries = kLayout.MaxInlineDentry();
  EXPECT_GT(dentries, 0U);
  EXPECT_EQ(kLayout.InlineDentryBitmapSize(), (dentries + 7) / 8);
  constexpr size_t kDentrySize = sizeof(DirEntry) + kDentrySlotLen;
  EXPECT_LE(kLayout.InlineDentryBitmapSize() + (dentries * kDentrySize), kLayout.MaxInlineData());
  // It does not have room for one more.
  EXPECT_GT(((dentries + 1) * kDentrySize * 8) + dentries + 1, kLayout.MaxInlineData() * 8);
}

TEST(InodeLayoutTest, Parts) {
  BlockBuffer<Node> node;
  Inode &inode = node->i;
  const uint8_t *block = node.get<uint8_t>();
  const InodeLayout layout(2 * sizeof(uint32_t), kInlineXattrAddrs);

  const std::span addrs = layout.Addrs(inode);
  ASSERT_EQ(addrs.data(), inode.i_addr + 2);
  ASSERT_EQ(addrs.size(), layout.AddrsPerInode());

  // The inline area follows the first block address.
  const std::span inline_data = layout.InlineData(inode);
  ASSERT_EQ(inline_data.data(), block + layout.InlineDataOffset());
  ASSERT_EQ(inline_data.data(), reinterpret_cast<const uint8_t *>(&addrs[1]));
  ASSERT_EQ(inline_data.size(), layout.MaxInlineData());
  ASSERT_EQ(inline_data.data() + inline_data.size(),
            reinterpret_cast<const uint8_t *>(addrs.data() + addrs.size()));
  // The block addresses end where the inline xattrs start in |i_addr|.
  ASSERT_EQ(addrs.data() + addrs.size(), inode.i_addr + kAddrsPerInode - kInlineXattrAddrs);

  // It keeps the bitmap, the entries and the names of inline dentries in order, and the names
  // end where it ends.
  const std::span bitmap = layout.InlineDentryBitmap(inode);
  const std::span entries = layout.InlineDentries(inode);
  const std::span names = layout.InlineDentryNames(inode);
  ASSERT_EQ(bitmap.data(), inline_data.data());
  ASSERT_EQ(bitmap.size(), layout.InlineDentryBitmapSize());
  ASSERT_EQ(entries.size(), layout.MaxInlineDentry());
  ASSERT_EQ(names.size(), layout.MaxInlineDentry());
  ASSERT_LE(bitmap.data() + bitmap.size(), reinterpret_cast<const uint8_t *>(entries.data()));
  ASSERT_EQ(reinterpret_cast<const uint8_t *>(entries.data()) + entries.size_bytes(),
            reinterpret_cast<const uint8_t *>(names.data()));
  ASSERT_EQ(reinterpret_cast<const uint8_t *>(names.data()) + names.size_bytes(),
            inline_data.data() + inline_data.size());
}

TEST(InodeLayoutTest, PartsOutOfInode) {
  BlockBuffer<Node> node;
  Inode &inode = node->i;
  // The values leave no block address in the inode.
  for (const InodeLayout &layout : {
           InodeLayout(sizeof(uint32_t) * kAddrsPerInode, 0),
           InodeLayout(0, kAddrsPerInode),
           InodeLayout(sizeof(uint32_t) * (kAddrsPerInode + 1), 0),
           InodeLayout(sizeof(uint32_t), std::numeric_limits<size_t>::max()),
       }) {
    EXPECT_EQ(layout.AddrsPerInode(), 0U);
    EXPECT_EQ(layout.MaxInlineData(), 0U);
    EXPECT_EQ(layout.MaxInlineDentry(), 0U);
    // It gives no address out of |i_addr|.
    EXPECT_EQ(layout.Addrs(inode).data(), nullptr);
    EXPECT_EQ(layout.InlineData(inode).data(), nullptr);
    EXPECT_EQ(layout.InlineDentryBitmap(inode).data(), nullptr);
    EXPECT_EQ(layout.InlineDentries(inode).data(), nullptr);
    EXPECT_EQ(layout.InlineDentryNames(inode).data(), nullptr);
  }
}

TEST(InodeLayoutTest, FromInode) {
  BlockBuffer<Node> node;
  Inode &inode = node->i;
  ASSERT_EQ(InodeLayout::FromInode(inode).AddrsPerInode(), size_t{kAddrsPerInode});

  // An inode with inline dentries or inline xattrs has the address entries for inline xattrs.
  for (const uint8_t flag : {kInlineDentry, kInlineXattr}) {
    inode.i_inline = flag;
    const InodeLayout layout = InodeLayout::FromInode(inode);
    ASSERT_EQ(layout.FirstAddrIndex(), 0U);
    ASSERT_EQ(layout.AddrsPerInode(), size_t{kAddrsPerInode} - kInlineXattrAddrs);
  }

  // An inode with extra attributes has their size, and the number of the entries for inline
  // xattrs if it has inline xattrs.
  inode.i_inline = kExtraAttr;
  inode.i_extra_isize = 3 * sizeof(uint32_t);
  inode.i_inline_xattr_size = 10;
  InodeLayout layout = InodeLayout::FromInode(inode);
  ASSERT_EQ(layout.FirstAddrIndex(), 3U);
  ASSERT_EQ(layout.AddrsPerInode(), size_t{kAddrsPerInode} - 3);
  inode.i_inline = kExtraAttr | kInlineXattr;
  layout = InodeLayout::FromInode(inode);
  ASSERT_EQ(layout.FirstAddrIndex(), 3U);
  ASSERT_EQ(layout.AddrsPerInode(), size_t{kAddrsPerInode} - 3 - 10);
  ASSERT_EQ(inode.MaxInlineData(), layout.MaxInlineData());

  // An inode with inline dentries has the entries for inline xattrs with extra attributes too.
  inode.i_inline = kExtraAttr | kInlineDentry;
  layout = InodeLayout::FromInode(inode);
  ASSERT_EQ(layout.FirstAddrIndex(), 3U);
  ASSERT_EQ(layout.AddrsPerInode(), size_t{kAddrsPerInode} - 3 - kInlineXattrAddrs);
  ASSERT_EQ(inode.MaxInlineData(), layout.MaxInlineData());
}

}  // namespace
}  // namespace f2fs
