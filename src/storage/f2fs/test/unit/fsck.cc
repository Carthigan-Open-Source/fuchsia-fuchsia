// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <limits>
#include <memory>
#include <string>
#include <string_view>
#include <vector>

#include "src/storage/f2fs/test/unit/test_env.h"
#include "unit_lib.h"

namespace f2fs {
namespace {

// It sets the CRC of |checkpoint|, and writes it to the first and last blocks of the checkpoint
// pack at |header_addr|.
void WriteCheckpoint(FsckWorker &fsck, BlockBuffer<Checkpoint> &checkpoint, block_t header_addr) {
  ASSERT_EQ(SetCheckpointCrc(checkpoint), ZX_OK);
  const block_t footer_addr = header_addr + checkpoint->cp_pack_total_block_count - 1;
  ASSERT_EQ(fsck.WriteBlock(checkpoint.get(), header_addr), ZX_OK);
  ASSERT_EQ(fsck.WriteBlock(checkpoint.get(), footer_addr), ZX_OK);
}

// It creates the file |name| in the root directory, unmounts f2fs, and returns the inode number
// of the file.
nid_t CreateFileAndUnmount(F2fsTestEnv &env, std::string_view name) {
  TestFile file = env.root().CreateFile(name);
  const nid_t ino = file ? file->GetKey() : 0;
  file.Close();
  env.Unmount();
  return ino;
}

TEST(FsckTest, InvalidSuperblockMagic) {
  F2fsTestEnv env({.mount = false});
  zx::result superblock = LoadSuperblock(env.device());
  ASSERT_TRUE(superblock.is_ok());

  FsckWorker fsck(env.TakeDevice(), FsckOptions{.repair = false});
  ASSERT_EQ(fsck.GetValidSuperblock(), ZX_OK);

  // Pollute the first superblock.
  superblock->magic = 0xdeadbeef;

  BlockBuffer block;
  memcpy(block.bytes().subspan<kSuperOffset, sizeof(Superblock)>().data(), superblock.value().get(),
         sizeof(Superblock));
  ASSERT_EQ(fsck.WriteBlock(block.get(), kSuperblockStart), ZX_OK);

  // 2nd superblock should be ok.
  ASSERT_EQ(fsck.GetValidSuperblock(), ZX_OK);
  ASSERT_EQ(fsck.Run(), ZX_OK);

  // Pollute the second superblock, fsck won't proceed.
  ASSERT_EQ(fsck.WriteBlock(block.get(), kSuperblockStart + 1), ZX_OK);
  ASSERT_EQ(fsck.Run(), ZX_ERR_NOT_FOUND);
}

TEST(FsckTest, InvalidCheckpointCrc) {
  F2fsTestEnv env({.mount = false});
  zx::result superblock = LoadSuperblock(env.device());
  ASSERT_TRUE(superblock.is_ok());

  FsckWorker fsck(env.TakeDevice(), FsckOptions{.repair = false});
  ASSERT_EQ(fsck.GetValidSuperblock(), ZX_OK);
  ASSERT_EQ(fsck.GetValidCheckpoint(), ZX_OK);

  // Read the 1st checkpoint pack header.
  const block_t first_checkpoint_header_addr = superblock->cp_blkaddr;
  ASSERT_TRUE(fsck.ValidateCheckpoint(first_checkpoint_header_addr).is_ok());
  BlockBuffer<Checkpoint> first_checkpoint_block;
  ASSERT_EQ(fsck.ReadBlock(first_checkpoint_block.get(), first_checkpoint_header_addr), ZX_OK);

  // Pollute the 1st checkpoint pack header and see validation fails.
  auto elapsed_time_saved = first_checkpoint_block->elapsed_time;
  first_checkpoint_block->elapsed_time = 0xdeadbeef;
  ASSERT_EQ(fsck.WriteBlock(first_checkpoint_block.get(), first_checkpoint_header_addr), ZX_OK);
  ASSERT_FALSE(fsck.ValidateCheckpoint(first_checkpoint_header_addr).is_ok());

  // Checkpoint load does not fail, since f2fs keeps 2 checkpoint packs.
  ASSERT_EQ(fsck.GetValidCheckpoint(), ZX_OK);

  // Read the 2nd checkpoint header.
  const block_t second_checkpoint_header_addr =
      first_checkpoint_header_addr + (1U << superblock->log_blocks_per_seg);
  ASSERT_TRUE(fsck.ValidateCheckpoint(second_checkpoint_header_addr).is_ok());
  BlockBuffer<Checkpoint> second_checkpoint_block;
  ASSERT_EQ(fsck.ReadBlock(second_checkpoint_block.get(), second_checkpoint_header_addr), ZX_OK);

  // This time pollute the checkpoint pack footer and see validation fails.
  const block_t second_checkpoint_footer_addr =
      second_checkpoint_header_addr + second_checkpoint_block->cp_pack_total_block_count - 1;
  ASSERT_EQ(fsck.ReadBlock(second_checkpoint_block.get(), second_checkpoint_footer_addr), ZX_OK);
  second_checkpoint_block->next_free_nid = 0xdeadbeef;
  ASSERT_EQ(fsck.WriteBlock(second_checkpoint_block.get(), second_checkpoint_footer_addr), ZX_OK);
  ASSERT_FALSE(fsck.ValidateCheckpoint(second_checkpoint_header_addr).is_ok());

  // Both checkpoint packs are polluted, checkpoint load fails.
  ASSERT_EQ(fsck.GetValidCheckpoint(), ZX_ERR_NOT_FOUND);
  ASSERT_EQ(fsck.Run(), ZX_ERR_NOT_FOUND);

  // This time roll back the 1st checkpoint header, leaving 2nd one polluted.
  first_checkpoint_block->elapsed_time = elapsed_time_saved;
  ASSERT_EQ(fsck.WriteBlock(first_checkpoint_block.get(), first_checkpoint_header_addr), ZX_OK);
  ASSERT_EQ(fsck.GetValidCheckpoint(), ZX_OK);
  ASSERT_EQ(fsck.Run(), ZX_OK);
}

TEST(FsckTest, UnreachableNatEntry) {
  constexpr uint32_t fake_nid = 13u;
  constexpr uint32_t fake_ino = 7u;
  constexpr uint32_t fake_block_addr = 123u;

  F2fsTestEnv env({.mount = false});
  zx::result superblock = LoadSuperblock(env.device());
  ASSERT_TRUE(superblock.is_ok());
  const block_t nat_blkaddr = superblock->nat_blkaddr;
  FsckWorker fsck(env.TakeDevice(), FsckOptions{.repair = false});

  // Read the NAT block.
  BlockBuffer<NatBlock> nat_block;
  ASSERT_EQ(fsck.ReadBlock(nat_block.get(), nat_blkaddr), ZX_OK);

  ASSERT_EQ(nat_block->entries[fake_nid].ino, 0u);
  ASSERT_EQ(nat_block->entries[fake_nid].block_addr, 0u);
  nat_block->entries[fake_nid] = {.ino = fake_ino, .block_addr = fake_block_addr};
  ASSERT_EQ(fsck.WriteBlock(nat_block.get(), nat_blkaddr), ZX_OK);

  // Check that the entry is correctly injected.
  ASSERT_EQ(fsck.DoMount(), ZX_OK);
  auto node_info = fsck.GetNodeInfo(fake_nid);
  ASSERT_TRUE(node_info.is_ok());
  ASSERT_EQ(node_info->nid, fake_nid);
  ASSERT_EQ(node_info->ino, fake_ino);
  ASSERT_EQ(node_info->blk_addr, fake_block_addr);

  // Fsck should fail at verifying stage.
  ASSERT_EQ(fsck.DoFsck(), ZX_ERR_INTERNAL);

  // Try repairing the NAT.
  ASSERT_EQ(fsck.RepairNat(), ZX_OK);

  // Re-read the nat to check it is repaired.
  ASSERT_EQ(fsck.ReadBlock(nat_block.get(), nat_blkaddr), ZX_OK);
  ASSERT_EQ(nat_block->entries[fake_nid].ino, 0u);
  ASSERT_EQ(nat_block->entries[fake_nid].block_addr, 0u);

  // Re-insert the unreachable entry.
  nat_block->entries[fake_nid] = {.ino = fake_ino, .block_addr = fake_block_addr};
  ASSERT_EQ(fsck.WriteBlock(nat_block.get(), nat_blkaddr), ZX_OK);

  // Check that the repair option works. |env| runs fsck again when it goes out of scope.
  env.PutDevice(fsck.Destroy());
  ASSERT_EQ(env.Fsck(FsckOptions{.repair = true}), ZX_OK);
}

TEST(FsckTest, UnreachableNatEntryCountedInCheckpoint) {
  constexpr uint32_t fake_nid = 13u;
  constexpr uint32_t fake_ino = 7u;
  constexpr uint32_t fake_block_addr = 123u;

  F2fsTestEnv env({.mount = false});
  zx::result superblock = LoadSuperblock(env.device());
  ASSERT_TRUE(superblock.is_ok());
  const block_t nat_blkaddr = superblock->nat_blkaddr;
  const block_t cp_blkaddr = superblock->cp_blkaddr;
  FsckWorker fsck(env.TakeDevice(), FsckOptions{.repair = false});

  // Insert an unreachable entry.
  BlockBuffer<NatBlock> nat_block;
  ASSERT_EQ(fsck.ReadBlock(nat_block.get(), nat_blkaddr), ZX_OK);
  ASSERT_EQ(nat_block->entries[fake_nid].ino, 0u);
  ASSERT_EQ(nat_block->entries[fake_nid].block_addr, 0u);
  nat_block->entries[fake_nid] = {.ino = fake_ino, .block_addr = fake_block_addr};
  ASSERT_EQ(fsck.WriteBlock(nat_block.get(), nat_blkaddr), ZX_OK);

  // Make the checkpoint count the entry, so that its node count is that of the NAT entries.
  BlockBuffer<Checkpoint> checkpoint;
  ASSERT_EQ(fsck.ReadBlock(checkpoint.get(), cp_blkaddr), ZX_OK);
  ASSERT_EQ(checkpoint->valid_node_count, 1u);
  checkpoint->valid_node_count = 2u;
  ASSERT_NO_FATAL_FAILURE(WriteCheckpoint(fsck, checkpoint, cp_blkaddr));

  // Fsck should fail at verifying stage, since it cannot reach the node of the entry.
  ASSERT_EQ(fsck.DoMount(), ZX_OK);
  ASSERT_EQ(fsck.DoFsck(), ZX_ERR_INTERNAL);
}

TEST(FsckTest, UnreachableNatEntryInJournal) {
  constexpr uint32_t fake_nid = 13u;
  constexpr uint32_t fake_ino = 7u;
  constexpr uint32_t fake_block_addr = 123u;

  F2fsTestEnv env({.mount = false});
  zx::result superblock = LoadSuperblock(env.device());
  ASSERT_TRUE(superblock.is_ok());
  const block_t cp_blkaddr = superblock->cp_blkaddr;
  FsckWorker fsck(env.TakeDevice(), FsckOptions{.repair = false});

  // Read the checkpoint to locate hot data summary (which holds Nat journal).
  BlockBuffer<Checkpoint> checkpoint;
  ASSERT_EQ(fsck.ReadBlock(checkpoint.get(), cp_blkaddr), ZX_OK);
  ASSERT_FALSE(checkpoint->ckpt_flags & static_cast<uint32_t>(CpFlag::kCpCompactSumFlag));
  const block_t summary_addr = cp_blkaddr + checkpoint->cp_pack_start_sum;

  // Read the hot data summary.
  BlockBuffer<SummaryBlock> hot_data_summary;
  ASSERT_EQ(fsck.ReadBlock(hot_data_summary.get(), summary_addr), ZX_OK);
  ASSERT_EQ(hot_data_summary->n_nats, 0);

  // Insert an unreachable entry.
  hot_data_summary->nat_j.entries[hot_data_summary->n_nats] = {
      .nid = fake_nid,
      .ne = {.ino = fake_ino, .block_addr = fake_block_addr},
  };
  hot_data_summary->n_nats += 1;
  ASSERT_EQ(fsck.WriteBlock(hot_data_summary.get(), summary_addr), ZX_OK);

  // Check that the entry is correctly injected.
  ASSERT_EQ(fsck.DoMount(), ZX_OK);
  auto node_info = fsck.GetNodeInfo(fake_nid);
  ASSERT_TRUE(node_info.is_ok());
  ASSERT_EQ(node_info->nid, fake_nid);
  ASSERT_EQ(node_info->ino, fake_ino);
  ASSERT_EQ(node_info->blk_addr, fake_block_addr);

  // Fsck should fail at verifying stage.
  ASSERT_EQ(fsck.DoFsck(), ZX_ERR_INTERNAL);

  // Try repairing the NAT.
  ASSERT_EQ(fsck.RepairNat(), ZX_OK);

  // Re-read the summary to check it is repaired.
  ASSERT_EQ(fsck.ReadBlock(hot_data_summary.get(), summary_addr), ZX_OK);
  ASSERT_EQ(hot_data_summary->n_nats, 0);

  // Re-insert the unreachable entry.
  hot_data_summary->nat_j.entries[hot_data_summary->n_nats] = {
      .nid = fake_nid,
      .ne = {.ino = fake_ino, .block_addr = fake_block_addr},
  };
  hot_data_summary->n_nats += 1;
  ASSERT_EQ(fsck.WriteBlock(hot_data_summary.get(), summary_addr), ZX_OK);

  // Check that the repair option works. |env| runs fsck again when it goes out of scope.
  env.PutDevice(fsck.Destroy());
  ASSERT_EQ(env.Fsck(FsckOptions{.repair = true}), ZX_OK);
}

TEST(FsckTest, UnreachableSitEntry) {
  constexpr uint32_t target_segment = 7u;
  constexpr uint32_t target_offset = 123u;

  F2fsTestEnv env({.mount = false});
  zx::result superblock = LoadSuperblock(env.device());
  ASSERT_TRUE(superblock.is_ok());
  const block_t sit_blkaddr = superblock->sit_blkaddr;
  FsckWorker fsck(env.TakeDevice(), FsckOptions{.repair = false});

  // Read the SIT block.
  BlockBuffer<SitBlock> sit_block;
  ASSERT_EQ(fsck.ReadBlock(sit_block.get(), sit_blkaddr), ZX_OK);

  // Insert an unreachable entry and update counter.
  // SIT is consistent itself but the entry is unreachable from the directory tree.
  PageBitmap bits(sit_block->entries[target_segment].valid_map, kSitVBlockMapSizeInBit);
  ASSERT_EQ(bits.Set(ToMsbFirst(target_offset)), false);

  sit_block->entries[target_segment].vblocks =
      static_cast<uint16_t>(sit_block->entries[target_segment].vblocks + 1);

  ASSERT_EQ(fsck.WriteBlock(sit_block.get(), sit_blkaddr), ZX_OK);

  // Fsck should fail at verifying stage.
  ASSERT_EQ(fsck.DoMount(), ZX_OK);
  ASSERT_EQ(fsck.DoFsck(), ZX_ERR_INTERNAL);

  // Try repairing the SIT.
  ASSERT_EQ(fsck.RepairSit(), ZX_OK);

  // Re-read the SIT block to check it is repaired.
  ASSERT_EQ(fsck.ReadBlock(sit_block.get(), sit_blkaddr), ZX_OK);
  ASSERT_EQ(bits.Set(ToMsbFirst(target_offset)), false);

  // Re-insert the unreachable entry.
  sit_block->entries[target_segment].vblocks =
      static_cast<uint16_t>(sit_block->entries[target_segment].vblocks + 1);
  ASSERT_EQ(fsck.WriteBlock(sit_block.get(), sit_blkaddr), ZX_OK);

  // Check that the repair option works. |env| runs fsck again when it goes out of scope.
  env.PutDevice(fsck.Destroy());
  ASSERT_EQ(env.Fsck(FsckOptions{.repair = true}), ZX_OK);
}

TEST(FsckTest, CorruptedSitEntryValidBlockCount) {
  constexpr uint32_t target_segment = 7u;

  F2fsTestEnv env({.mount = false, .fsck_on_exit = false});
  zx::result superblock = LoadSuperblock(env.device());
  ASSERT_TRUE(superblock.is_ok());
  const block_t sit_blkaddr = superblock->sit_blkaddr;
  FsckWorker fsck(env.TakeDevice(), FsckOptions{.repair = false});

  BlockBuffer<SitBlock> sit_block;
  ASSERT_EQ(fsck.ReadBlock(sit_block.get(), sit_blkaddr), ZX_OK);

  // Corrupt vblocks without updating valid_map so CheckBlockCount() rejects the SIT entry.
  sit_block->entries[target_segment].vblocks =
      static_cast<uint16_t>(sit_block->entries[target_segment].vblocks + 1);
  ASSERT_EQ(fsck.WriteBlock(sit_block.get(), sit_blkaddr), ZX_OK);

  ASSERT_EQ(fsck.DoMount(), ZX_ERR_INTERNAL);
  env.PutDevice(fsck.Destroy());
}

TEST(FsckTest, UnreachableSitEntryInJournal) {
  constexpr uint32_t target_entry_index = 3u;
  constexpr uint32_t target_offset = 123u;

  F2fsTestEnv env({.mount = false});
  zx::result superblock = LoadSuperblock(env.device());
  ASSERT_TRUE(superblock.is_ok());
  const block_t cp_blkaddr = superblock->cp_blkaddr;
  FsckWorker fsck(env.TakeDevice(), FsckOptions{.repair = false});

  // Read the checkpoint to locate cold data summary (which holds Sit journal).
  BlockBuffer<Checkpoint> checkpoint;
  ASSERT_EQ(fsck.ReadBlock(checkpoint.get(), cp_blkaddr), ZX_OK);
  ASSERT_FALSE(checkpoint->ckpt_flags & static_cast<uint32_t>(CpFlag::kCpCompactSumFlag));
  auto offset = cp_blkaddr + checkpoint->cp_pack_start_sum + 2;

  // Read the cold data summary.
  BlockBuffer<SummaryBlock> cold_data_summary;
  ASSERT_EQ(fsck.ReadBlock(cold_data_summary.get(), offset), ZX_OK);

  // Sit journal holds 6 summaries for open segments.
  // Set an address bit that is unreachable.
  SitEntry &target_sit_entry = cold_data_summary->sit_j.entries[target_entry_index].se;
  PageBitmap bits(target_sit_entry.valid_map, kSitVBlockMapSizeInBit);
  ASSERT_EQ(bits.Set(ToMsbFirst(target_offset)), false);
  target_sit_entry.vblocks = static_cast<uint16_t>(target_sit_entry.vblocks + 1);

  ASSERT_EQ(fsck.WriteBlock(cold_data_summary.get(), offset), ZX_OK);

  // Fsck should fail at verifying stage.
  ASSERT_EQ(fsck.DoMount(), ZX_OK);
  ASSERT_EQ(fsck.DoFsck(), ZX_ERR_INTERNAL);

  // Try repairing the SIT.
  ASSERT_EQ(fsck.RepairSit(), ZX_OK);

  // Re-read the summary to check it is repaired.
  ASSERT_EQ(fsck.ReadBlock(cold_data_summary.get(), offset), ZX_OK);
  ASSERT_EQ(bits.Test(ToMsbFirst(target_offset)), false);

  // Re-insert the unreachable entry.
  SitEntry &reinsert_sit_entry = cold_data_summary->sit_j.entries[target_entry_index].se;
  PageBitmap reinsert_bits(reinsert_sit_entry.valid_map, kSitVBlockMapSizeInBit);
  ASSERT_EQ(reinsert_bits.Set(ToMsbFirst(target_offset)), false);
  reinsert_sit_entry.vblocks = static_cast<uint16_t>(reinsert_sit_entry.vblocks + 1);
  ASSERT_EQ(fsck.WriteBlock(cold_data_summary.get(), offset), ZX_OK);

  // Check that the repair option works. |env| runs fsck again when it goes out of scope.
  env.PutDevice(fsck.Destroy());
  ASSERT_EQ(env.Fsck(FsckOptions{.repair = true}), ZX_OK);
}

TEST(FsckTest, OrphanNodes) {
  F2fsTestEnv env;

  // Preconditioning
  TestFile file = env.root().CreateFile("test");
  ASSERT_TRUE(file);

  char buf[kBlockSize] = {
      0,
  };
  file.Append(buf, kBlockSize);
  file->Writeback(true, true);
  env.fs().SyncFs(false);

  env.root().DeleteFile("test");
  env.fs().SyncFs(false);

  file.Close();
  env.PowerCut();

  FsckWorker fsck(env.TakeDevice(), FsckOptions{.repair = false});
  ASSERT_EQ(fsck.DoMount(), ZX_OK);
  ASSERT_EQ(fsck.DoFsck(), ZX_OK);
}

TEST(FsckTest, InvalidBlockAddress) {
  F2fsTestEnv env({.mount = false});

  FsckWorker fsck(env.TakeDevice(), FsckOptions{.repair = false});
  ASSERT_EQ(fsck.DoMount(), ZX_OK);
  ASSERT_EQ(fsck.IsValidBlockAddress(0U), false);
  ASSERT_EQ(fsck.IsValidBlockAddress(std::numeric_limits<uint32_t>::max()), false);
}

TEST(FsckTest, InvalidNatEntry) {
  F2fsTestEnv env;

  // Preconditioning
  // Find data blkaddr.
  zx::result addrs_or = env.root()->FindAddresses(0, 1);
  ASSERT_TRUE(addrs_or.is_ok());
  const block_t data_blkaddr = addrs_or->front();

  // To allocate new node segment, the number of files must be bigger than
  // kDefaultBlocksPerSegment.
  std::vector<TestFile> files;
  for (uint32_t i = 0; i < kDefaultBlocksPerSegment; ++i) {
    files.push_back(env.root().CreateFile("test" + std::to_string(i)));
    ASSERT_TRUE(files.back());
  }
  files.clear();
  env.Unmount();

  const ino_t kTestIno = 4;
  FsckWorker fsck(env.TakeDevice(), FsckOptions{.repair = false});
  ASSERT_EQ(fsck.DoMount(), ZX_OK);

  // Read the NAT block.
  auto block_off = kTestIno / kNatEntryPerBlock;
  auto entry_off = kTestIno % kNatEntryPerBlock;
  auto seg_off = block_off >> fsck.GetSuperblockInfo().GetLogBlocksPerSeg();
  auto nat_blkaddr = (fsck.GetNodeManager().GetNatAddress() +
                      (seg_off << fsck.GetSuperblockInfo().GetLogBlocksPerSeg() << 1) +
                      (block_off & ((1 << fsck.GetSuperblockInfo().GetLogBlocksPerSeg()) - 1)));

  if (fsck.GetNodeManager().GetNatBitmap().GetOne(ToMsbFirst(block_off))) {
    nat_blkaddr += fsck.GetSuperblockInfo().GetBlocksPerSeg();
  }

  BlockBuffer<NatBlock> nat_block;
  ASSERT_EQ(fsck.ReadBlock(nat_block.get(), nat_blkaddr), ZX_OK);

  // Corrupt root_ino block address.
  ASSERT_EQ(nat_block->entries[entry_off].ino, kTestIno);
  ASSERT_NE(nat_block->entries[entry_off].block_addr, data_blkaddr);
  nat_block->entries[entry_off] = {.ino = kTestIno,
                                   .block_addr = nat_block->entries[entry_off].block_addr + 1};
  ASSERT_EQ(fsck.WriteBlock(nat_block.get(), nat_blkaddr), ZX_OK);

  // Fsck should fail at verifying stage.
  ASSERT_EQ(fsck.DoFsck(), ZX_ERR_INTERNAL);

  // Corrupt root_ino block address.
  nat_block->entries[entry_off] = {.ino = kTestIno, .block_addr = data_blkaddr};
  ASSERT_EQ(fsck.WriteBlock(nat_block.get(), nat_blkaddr), ZX_OK);

  // Fsck should fail at verifying stage.
  ASSERT_EQ(fsck.DoFsck(), ZX_ERR_INTERNAL);

  // Corrupt root_ino block address.
  nat_block->entries[entry_off] = {.ino = kTestIno, .block_addr = kNewAddr};
  ASSERT_EQ(fsck.WriteBlock(nat_block.get(), nat_blkaddr), ZX_OK);

  // Fsck should fail at verifying stage.
  ASSERT_EQ(fsck.DoFsck(), ZX_ERR_INTERNAL);
}

TEST(FsckTest, InvalidSsaEntry) {
  F2fsTestEnv env;

  // Preconditioning
  TestFile file = env.root().CreateFile("test");
  ASSERT_TRUE(file);
  // To allocate new data segment, kBufferSize must be bigger than f2fs segment size.
  constexpr uint32_t kBufferSize = kBlockSize * (kDefaultBlocksPerSegment + 1);
  std::vector<char> buf(kBufferSize);
  file.Append(buf.data(), kBufferSize);
  file->Writeback(true, true);

  // Find data blkaddr.
  const ino_t target_file_ino = file->GetKey();
  zx::result addrs_or = file->FindAddresses(0, 1);
  ASSERT_TRUE(addrs_or.is_ok());
  const block_t data_blkaddr = addrs_or->front();

  file.Close();
  env.Unmount();

  FsckWorker fsck(env.TakeDevice(), FsckOptions{.repair = false});
  ASSERT_EQ(fsck.DoMount(), ZX_OK);

  // Read the SSA block.
  auto segno = fsck.GetSegmentNumber(data_blkaddr);
  auto blkoff_from_main = data_blkaddr - fsck.GetSegmentManager().GetMainAreaStartBlock();
  uint32_t offset = blkoff_from_main % (1 << fsck.GetSuperblockInfo().GetLogBlocksPerSeg());

  {
    BlockBuffer<SummaryBlock> ssa_block;
    block_t ssa_blkaddr = fsck.GetSegmentManager().GetSumBlock(segno);
    ASSERT_EQ(fsck.ReadBlock(ssa_block.get(), ssa_blkaddr), ZX_OK);

    // Corrupt root_ino block address.
    ASSERT_EQ(ssa_block->entries[offset].nid, target_file_ino);
    ssa_block->entries[offset].nid += 1;
    ASSERT_EQ(fsck.WriteBlock(ssa_block.get(), ssa_blkaddr), ZX_OK);
  }

  // Fsck should fail at verifying stage.
  ASSERT_EQ(fsck.DoFsck(), ZX_ERR_INTERNAL);
}

TEST(FsckTest, InvalidSsaEntryOfNode) {
  F2fsTestEnv env;

  // To have a node segment whose summary block is in SSA, the number of files must be bigger than
  // kDefaultBlocksPerSegment.
  std::vector<TestFile> files;
  for (uint32_t i = 0; i < kDefaultBlocksPerSegment; ++i) {
    files.push_back(env.root().CreateFile("test" + std::to_string(i)));
    ASSERT_TRUE(files.back());
  }
  files.clear();
  env.Unmount();

  const nid_t kTestIno = 4;
  FsckWorker fsck(env.TakeDevice(), FsckOptions{.repair = false});
  ASSERT_EQ(fsck.DoMount(), ZX_OK);
  ASSERT_EQ(fsck.DoFsck(), ZX_OK);

  // Read the SSA block for the inode block of |kTestIno|.
  auto node_info = fsck.GetNodeInfo(kTestIno);
  ASSERT_TRUE(node_info.is_ok());
  const block_t node_blkaddr = node_info->blk_addr;
  auto segno = fsck.GetSegmentNumber(node_blkaddr);
  auto blkoff_from_main = node_blkaddr - fsck.GetSegmentManager().GetMainAreaStartBlock();
  uint32_t offset = blkoff_from_main % (1 << fsck.GetSuperblockInfo().GetLogBlocksPerSeg());

  BlockBuffer<SummaryBlock> ssa_block;
  block_t ssa_blkaddr = fsck.GetSegmentManager().GetSumBlock(segno);
  ASSERT_EQ(fsck.ReadBlock(ssa_block.get(), ssa_blkaddr), ZX_OK);

  // Corrupt the nid of the summary entry. The NAT entry and the node block stay valid.
  ASSERT_EQ(ssa_block->entries[offset].nid, kTestIno);
  ssa_block->entries[offset].nid = kTestIno + 1;
  ASSERT_EQ(fsck.WriteBlock(ssa_block.get(), ssa_blkaddr), ZX_OK);

  // Fsck should fail at verifying stage.
  ASSERT_EQ(fsck.DoFsck(), ZX_ERR_INTERNAL);
}

TEST(FsckTest, WrongInodeHardlinkCount) {
  F2fsTestEnv env;

  TestFile file = env.root().CreateFile("file");
  ASSERT_TRUE(file);
  ASSERT_EQ(env.root()->Link("link", fbl::RefPtr<File>(file.get())), ZX_OK);
  ASSERT_EQ(env.root()->Link("link2", fbl::RefPtr<File>(file.get())), ZX_OK);

  // Save the inode number for fsck to retrieve it.
  const nid_t ino = file->GetKey();
  const uint32_t links = file->GetLinkCount();
  ASSERT_EQ(links, 3u);

  file.Close();
  env.Unmount();

  FsckWorker fsck(env.TakeDevice(), FsckOptions{.repair = false});
  ASSERT_EQ(fsck.DoMount(), ZX_OK);

  // Retrieve the node block with the saved ino.
  BlockBuffer<Node> node_block;
  auto node_info_or = fsck.ReadNodeBlock(ino, node_block);
  ASSERT_TRUE(node_info_or.is_ok());

  auto node_info = std::move(*node_info_or);

  // This inode has link count 3.
  ASSERT_EQ(node_block->i.i_links, links);

  // Inject fault at link count and see fsck detects it.
  node_block->i.i_links = 1u;
  ASSERT_EQ(fsck.WriteBlock(node_block.get(), node_info.blk_addr), ZX_OK);
  ASSERT_EQ(fsck.DoFsck(), ZX_ERR_INTERNAL);

  // Repair the link count and fsck should succeed.
  ASSERT_EQ(fsck.RepairInodeLinks(), ZX_OK);
  ASSERT_EQ(fsck.DoFsck(), ZX_OK);

  // Repeat above for some other values.
  node_block->i.i_links = 2u;
  ASSERT_EQ(fsck.WriteBlock(node_block.get(), node_info.blk_addr), ZX_OK);
  ASSERT_EQ(fsck.DoFsck(), ZX_ERR_INTERNAL);
  ASSERT_EQ(fsck.RepairInodeLinks(), ZX_OK);
  ASSERT_EQ(fsck.DoFsck(), ZX_OK);

  node_block->i.i_links = links + 1;
  ASSERT_EQ(fsck.WriteBlock(node_block.get(), node_info.blk_addr), ZX_OK);
  ASSERT_EQ(fsck.DoFsck(), ZX_ERR_INTERNAL);
  ASSERT_EQ(fsck.RepairInodeLinks(), ZX_OK);
  ASSERT_EQ(fsck.DoFsck(), ZX_OK);

  node_block->i.i_links = 0xdeadbeef;
  ASSERT_EQ(fsck.WriteBlock(node_block.get(), node_info.blk_addr), ZX_OK);
  ASSERT_EQ(fsck.DoFsck(), ZX_ERR_INTERNAL);
  ASSERT_EQ(fsck.RepairInodeLinks(), ZX_OK);
  ASSERT_EQ(fsck.DoFsck(), ZX_OK);
}

TEST(FsckTest, InconsistentCheckpointNodeCount) {
  F2fsTestEnv env({.mount = false});
  zx::result superblock = LoadSuperblock(env.device());
  ASSERT_TRUE(superblock.is_ok());
  const block_t cp_blkaddr = superblock->cp_blkaddr;
  FsckWorker fsck(env.TakeDevice(), FsckOptions{.repair = false});

  ASSERT_EQ(fsck.GetValidSuperblock(), ZX_OK);
  ASSERT_EQ(fsck.GetValidCheckpoint(), ZX_OK);
  ASSERT_TRUE(fsck.ValidateCheckpoint(cp_blkaddr).is_ok());

  // Read the 1st checkpoint pack header.
  BlockBuffer<Checkpoint> checkpoint;
  ASSERT_EQ(fsck.ReadBlock(checkpoint.get(), cp_blkaddr), ZX_OK);

  // Modify the checkpoint's node count (and CRC), and write the 1st checkpoint pack, header and
  // footer both.
  ASSERT_EQ(checkpoint->valid_node_count, 1u);
  checkpoint->valid_node_count = 2u;
  ASSERT_NO_FATAL_FAILURE(WriteCheckpoint(fsck, checkpoint, cp_blkaddr));

  // Fsck should fail at verifying stage.
  ASSERT_EQ(fsck.DoMount(), ZX_OK);
  ASSERT_EQ(fsck.DoFsck(), ZX_ERR_INTERNAL);

  // Try repairing the checkpoint.
  ASSERT_EQ(fsck.RepairCheckpoint(), ZX_OK);

  // Re-read the checkpoint pack header to check it is repaired.
  ASSERT_EQ(fsck.ReadBlock(checkpoint.get(), cp_blkaddr), ZX_OK);
  ASSERT_EQ(checkpoint->valid_node_count, 1u);
  BlockBuffer<Checkpoint> expected_checkpoint(checkpoint);
  ASSERT_EQ(SetCheckpointCrc(expected_checkpoint), ZX_OK);
  ASSERT_EQ(std::memcmp(checkpoint.get(), expected_checkpoint.get(), kBlockSize), 0);

  // Re-insert the flaw.
  checkpoint->valid_node_count = 2u;
  ASSERT_NO_FATAL_FAILURE(WriteCheckpoint(fsck, checkpoint, cp_blkaddr));

  // Check that the repair option works. |env| runs fsck again when it goes out of scope.
  env.PutDevice(fsck.Destroy());
  ASSERT_EQ(env.Fsck(FsckOptions{.repair = true}), ZX_OK);
}

TEST(FsckTest, InconsistentInodeFooter) {
  F2fsTestEnv env;

  // Create a directory.
  TestDir dir = env.root().CreateDir("test");
  ASSERT_TRUE(dir);

  // Save the inode number for fsck to retrieve it.
  const nid_t ino = dir->GetKey();

  dir.Close();
  env.Unmount();

  FsckWorker fsck(env.TakeDevice(), FsckOptions{.repair = false});
  ASSERT_EQ(fsck.DoMount(), ZX_OK);

  // Retrieve the node block with the saved ino.
  BlockBuffer<Node> node_block;
  auto node_info_or = fsck.ReadNodeBlock(ino, node_block);
  ASSERT_TRUE(node_info_or.is_ok());

  auto node_info = std::move(*node_info_or);
  ASSERT_EQ(fsck.ValidateNodeBlock(*node_block, node_info, FileType::kFtDir, NodeType::kTypeInode),
            ZX_OK);

  // Corrupt the node footer and see if fsck can detect it.
  node_block->footer.nid = 0xdeadbeef;
  EXPECT_EQ(fsck.ValidateNodeBlock(*node_block, node_info, FileType::kFtDir, NodeType::kTypeInode),
            ZX_ERR_INTERNAL);

  node_block->footer.nid = ino;
  node_block->footer.ino = 0xdeadbeef;
  EXPECT_EQ(fsck.ValidateNodeBlock(*node_block, node_info, FileType::kFtDir, NodeType::kTypeInode),
            ZX_ERR_INTERNAL);

  ASSERT_EQ(fsck.WriteBlock(node_block.get(), node_info.blk_addr), ZX_OK);
  ASSERT_EQ(fsck.Run(), ZX_ERR_INTERNAL);
}

TEST(FsckTest, InodeLinkCountAndBlockCount) {
  F2fsTestEnv env;

  // Create a file, and save the inode number for fsck to retrieve it.
  const nid_t ino = CreateFileAndUnmount(env, "test");

  FsckWorker fsck(env.TakeDevice(), FsckOptions{.repair = false});
  ASSERT_EQ(fsck.DoMount(), ZX_OK);

  // Retrieve the node block with the saved ino.
  BlockBuffer<Node> node_block;
  auto node_info_or = fsck.ReadNodeBlock(ino, node_block);
  ASSERT_TRUE(node_info_or.is_ok());

  auto node_info = std::move(*node_info_or);
  ASSERT_EQ(fsck.ValidateNodeBlock(*node_block, node_info, FileType::kFtDir, NodeType::kTypeInode),
            ZX_OK);

  // Corrupt the link count and see if fsck can detect it.
  auto links = node_block->i.i_links;
  node_block->i.i_links = 0xdeadbeef;
  ASSERT_EQ(fsck.WriteBlock(node_block.get(), node_info.blk_addr), ZX_OK);
  EXPECT_EQ(fsck.Run(), ZX_ERR_INTERNAL);

  // Corrupt the block count and see if fsck can detect it.
  node_block->i.i_links = links;
  node_block->i.i_blocks = 0xdeadbeef;
  ASSERT_EQ(fsck.WriteBlock(node_block.get(), node_info.blk_addr), ZX_OK);
  EXPECT_EQ(fsck.Run(), ZX_ERR_INTERNAL);
}

TEST(FsckTest, InvalidInlineLayout) {
  F2fsTestEnv env;

  // Create a file that has no data blocks, and save the inode number for fsck to retrieve it.
  const nid_t ino = CreateFileAndUnmount(env, "test");

  FsckWorker fsck(env.TakeDevice(), FsckOptions{.repair = false});
  ASSERT_EQ(fsck.DoMount(), ZX_OK);

  // Retrieve the node block with the saved ino.
  BlockBuffer<Node> node_block;
  auto node_info_or = fsck.ReadNodeBlock(ino, node_block);
  ASSERT_TRUE(node_info_or.is_ok());
  auto node_info = std::move(*node_info_or);

  // Reserve the extra attributes and the inline xattr area with valid sizes.
  node_block->i.i_inline |= kExtraAttr | kInlineXattr;
  node_block->i.i_extra_isize = kMinExtraAttrSize;
  node_block->i.i_inline_xattr_size = uint16_t{kInlineXattrAddrs};
  ASSERT_EQ(fsck.WriteBlock(node_block.get(), node_info.blk_addr), ZX_OK);
  EXPECT_EQ(fsck.Run(), ZX_OK);

  // Shrink the inline xattr area and see if fsck can detect it.
  node_block->i.i_inline_xattr_size = uint16_t{10};
  ASSERT_EQ(fsck.WriteBlock(node_block.get(), node_info.blk_addr), ZX_OK);
  EXPECT_EQ(fsck.Run(), ZX_ERR_INTERNAL);

  // Grow the inline xattr area beyond the block address array and see if fsck can detect it.
  node_block->i.i_inline_xattr_size = uint16_t{kAddrsPerInode + 1};
  ASSERT_EQ(fsck.WriteBlock(node_block.get(), node_info.blk_addr), ZX_OK);
  EXPECT_EQ(fsck.Run(), ZX_ERR_INTERNAL);

  // Grow the extra attributes beyond the inode of an inline file and see if fsck can detect it.
  node_block->i.i_inline_xattr_size = uint16_t{kInlineXattrAddrs};
  node_block->i.i_inline |= kInlineData;
  node_block->i.i_extra_isize = uint16_t{kBlockSize};
  ASSERT_EQ(fsck.WriteBlock(node_block.get(), node_info.blk_addr), ZX_OK);
  EXPECT_EQ(fsck.Run(), ZX_ERR_INTERNAL);
}

TEST(FsckTest, InvalidNextOffsetInCurseg) {
  F2fsTestEnv env({.mount = false});
  zx::result superblock = LoadSuperblock(env.device());
  ASSERT_TRUE(superblock.is_ok());
  const block_t cp_blkaddr = superblock->cp_blkaddr;
  FsckWorker fsck(env.TakeDevice(), FsckOptions{.repair = false});

  ASSERT_EQ(fsck.GetValidSuperblock(), ZX_OK);
  ASSERT_EQ(fsck.GetValidCheckpoint(), ZX_OK);
  ASSERT_TRUE(fsck.ValidateCheckpoint(cp_blkaddr).is_ok());

  // Read the 1st checkpoint pack header.
  BlockBuffer<Checkpoint> checkpoint;
  ASSERT_EQ(fsck.ReadBlock(checkpoint.get(), cp_blkaddr), ZX_OK);

  // Corrupt the next_blkoff for hot node curseg (and CRC), and write the 1st checkpoint pack,
  // header and footer both.
  ASSERT_EQ(checkpoint->cur_node_blkoff[0], uint16_t{1});
  checkpoint->cur_node_blkoff[0] = 0;
  ASSERT_NO_FATAL_FAILURE(WriteCheckpoint(fsck, checkpoint, cp_blkaddr));

  // Fsck should fail at verifying stage, try repair.
  ASSERT_EQ(fsck.DoMount(), ZX_OK);
  ASSERT_EQ(fsck.DoFsck(), ZX_ERR_INTERNAL);
  ASSERT_EQ(fsck.RepairCheckpoint(), ZX_OK);

  // Re-read the checkpoint pack header to check it is repaired.
  ASSERT_EQ(fsck.ReadBlock(checkpoint.get(), cp_blkaddr), ZX_OK);
  ASSERT_EQ(checkpoint->cur_node_blkoff[0], uint16_t{1});

  // Insert the flaw again, for hot data curseg.
  checkpoint->cur_data_blkoff[0] = 0;
  ASSERT_NO_FATAL_FAILURE(WriteCheckpoint(fsck, checkpoint, cp_blkaddr));

  // Fsck should fail at verifying stage, try repair.
  ASSERT_EQ(fsck.DoMount(), ZX_OK);
  ASSERT_EQ(fsck.DoFsck(), ZX_ERR_INTERNAL);
  ASSERT_EQ(fsck.RepairCheckpoint(), ZX_OK);

  // Re-read the checkpoint pack header to check it is repaired.
  ASSERT_EQ(fsck.ReadBlock(checkpoint.get(), cp_blkaddr), ZX_OK);
  ASSERT_EQ(checkpoint->cur_data_blkoff[0], uint16_t{1});
}

TEST(FsckTest, WrongDataExistFlag) {
  F2fsTestEnv env;

  // Write string in inode and verify
  TestFile file = env.root().CreateFile("file");
  ASSERT_TRUE(file);
  file->SetFlag(InodeInfoFlag::kInlineData);

  const std::string_view data_string = "hello";
  file.AppendInline(data_string.data(), data_string.size());
  ASSERT_EQ(file->GetSize(), data_string.size());

  auto r_buf = std::make_unique<char[]>(data_string.size());
  size_t out;
  ASSERT_EQ(file.Read(r_buf.get(), data_string.size(), 0, &out), ZX_OK);
  ASSERT_EQ(out, data_string.size());
  ASSERT_EQ(memcmp(r_buf.get(), data_string.data(), data_string.size()), 0);
  // read() migrated inline data to a file block.
  ASSERT_FALSE(file->TestFlag(InodeInfoFlag::kInlineData));

  // fill inline data again.
  file->Truncate(0);
  file->SetFlag(InodeInfoFlag::kInlineData);
  file.AppendInline(data_string.data(), data_string.size());

  // Save the inode number for fsck to retrieve it
  const nid_t ino = file->GetKey();

  file.Close();
  env.Unmount();

  FsckWorker fsck(env.TakeDevice(), FsckOptions{.repair = false});
  ASSERT_EQ(fsck.DoMount(), ZX_OK);

  // Retrieve node block with saved ino
  BlockBuffer<Node> node_block;
  auto node_info_or = fsck.ReadNodeBlock(ino, node_block);
  ASSERT_TRUE(node_info_or.is_ok());

  auto node_info = std::move(*node_info_or);

  // Data exist flag should be set
  ASSERT_NE(node_block->i.i_inline & kDataExist, 0);

  // Inject fault and see fsck detects it
  node_block->i.i_inline &= ~kDataExist;
  ASSERT_EQ(fsck.WriteBlock(node_block.get(), node_info.blk_addr), ZX_OK);
  ASSERT_EQ(fsck.DoFsck(), ZX_ERR_INTERNAL);

  // Run fsck again with repair option
  FsckWorker fsck_repair(fsck.Destroy(), FsckOptions{.repair = true});
  ASSERT_EQ(fsck_repair.Run(), ZX_OK);

  // Then check if the flag is fixed
  ASSERT_EQ(fsck_repair.DoMount(), ZX_OK);
  node_info_or = fsck_repair.ReadNodeBlock(ino, node_block);
  ASSERT_TRUE(node_info_or.is_ok());

  ASSERT_NE(node_block->i.i_inline & kDataExist, 0);
}

TEST(FsckTest, AllocateFreeSegmapInfoAfterSPO) {
  F2fsTestEnv env;

  // Checkpoint without unmount flag
  env.fs().SyncFs();
  env.PowerCut();

  FsckWorker fsck(env.TakeDevice(), FsckOptions{.repair = false});

  ASSERT_EQ(fsck.DoMount(), ZX_OK);

  // Check FreeSegmapInfo is valid
  ASSERT_NE(&fsck.GetSegmentManager().GetFreeSegmentInfo(), nullptr);
  ASSERT_EQ(fsck.GetSegmentManager().GetFreeSegmentInfo().free_segments, 0U);
  ASSERT_EQ(fsck.GetSegmentManager().GetFreeSegmentInfo().free_sections, 0U);

  // fsck with valid FreeSegmapInfo
  ASSERT_EQ(fsck.Run(), ZX_OK);
}

TEST(FsckTest, InvalidCheckpointChecksumOffset) {
  F2fsTestEnv env({.mount = false});
  zx::result superblock = LoadSuperblock(env.device());
  ASSERT_TRUE(superblock.is_ok());

  FsckWorker fsck(env.TakeDevice(), FsckOptions{.repair = false});
  ASSERT_EQ(fsck.GetValidSuperblock(), ZX_OK);

  // The first and last blocks of a checkpoint pack have the checkpoint.
  const block_t header_addr = superblock->cp_blkaddr;
  BlockBuffer<Checkpoint> checkpoint;
  ASSERT_EQ(fsck.ReadBlock(checkpoint.get(), header_addr), ZX_OK);

  const struct {
    uint32_t checksum_offset;
    bool is_valid;
  } cases[] = {
      {kChecksumOffset, true},
      // It is not aligned.
      {kChecksumOffset - 2, false},
      // It is in the header.
      {Checkpoint::GetHeaderByteSize() - static_cast<uint32_t>(sizeof(uint32_t)), false},
  };
  for (const auto &c : cases) {
    BlockBuffer<Checkpoint> block(checkpoint);
    block->checksum_offset = c.checksum_offset;
    ASSERT_NO_FATAL_FAILURE(WriteCheckpoint(fsck, block, header_addr));
    EXPECT_EQ(fsck.ValidateCheckpoint(header_addr).is_ok(), c.is_valid) << c.checksum_offset;
  }
}

TEST(FsckTest, InvalidCpPackTotalBlockCount) {
  F2fsTestEnv env({.mount = false});
  zx::result superblock = LoadSuperblock(env.device());
  ASSERT_TRUE(superblock.is_ok());

  FsckWorker fsck(env.TakeDevice(), FsckOptions{.repair = false});
  ASSERT_EQ(fsck.GetValidSuperblock(), ZX_OK);

  const block_t header_addr = superblock->cp_blkaddr;
  BlockBuffer<Checkpoint> checkpoint;
  ASSERT_EQ(fsck.ReadBlock(checkpoint.get(), header_addr), ZX_OK);
  ASSERT_TRUE(fsck.ValidateCheckpoint(header_addr).is_ok());

  // A checkpoint pack has more than two blocks.
  for (uint32_t count : {1U, 2U}) {
    BlockBuffer<Checkpoint> block(checkpoint);
    block->cp_pack_total_block_count = count;
    ASSERT_NO_FATAL_FAILURE(WriteCheckpoint(fsck, block, header_addr));
    EXPECT_FALSE(fsck.ValidateCheckpoint(header_addr).is_ok()) << count;
    // The other checkpoint pack is valid.
    EXPECT_EQ(fsck.GetValidCheckpoint(), ZX_OK) << count;
  }

  // A checkpoint pack stays in a segment. With the count below, the last block of the pack is
  // the first block of the next segment, which gets a copy of the checkpoint.
  const uint32_t blocks_per_seg = 1U << superblock->log_blocks_per_seg;
  checkpoint->cp_pack_total_block_count = blocks_per_seg + 1;
  ASSERT_NO_FATAL_FAILURE(WriteCheckpoint(fsck, checkpoint, header_addr));
  EXPECT_FALSE(fsck.ValidateCheckpoint(header_addr).is_ok());
}

TEST(FsckTest, VerboseWithMaxNameLen) {
  F2fsTestEnv env;
  CreateFileAndUnmount(env, std::string(kMaxNameLen, 'a'));

  // It prints the name of every directory entry.
  FsckWorker fsck(env.TakeDevice(), FsckOptions{.verbose = true});
  ASSERT_EQ(fsck.Run(), ZX_OK);
}

TEST(FsckTest, PrintInodeWithMaxNameLen) {
  F2fsTestEnv env;
  const nid_t ino = CreateFileAndUnmount(env, std::string(kMaxNameLen, 'a'));

  FsckWorker fsck(env.TakeDevice(), FsckOptions{.repair = false});
  ASSERT_EQ(fsck.DoMount(), ZX_OK);

  BlockBuffer<Node> node_block;
  zx::result node_info = fsck.ReadNodeBlock(ino, node_block);
  ASSERT_TRUE(node_info.is_ok());
  ASSERT_EQ(node_block->i.i_namelen, kMaxNameLen);

  // It prints the inode including its name when the block count is invalid.
  node_block->i.i_blocks = 0xdeadbeef;
  ASSERT_EQ(fsck.WriteBlock(node_block.get(), node_info->blk_addr), ZX_OK);
  EXPECT_EQ(fsck.Run(), ZX_ERR_INTERNAL);
}

TEST(FsckTest, InvalidOrphanEntryCount) {
  F2fsTestEnv env;

  TestFile file = env.root().CreateFile("orphan_test");
  ASSERT_TRUE(file);
  env.root().DeleteFile("orphan_test");
  env.fs().SyncFs(false);
  file.Close();
  env.PowerCut();

  FsckWorker fsck(env.TakeDevice(), FsckOptions{.repair = false});
  ASSERT_EQ(fsck.DoMount(), ZX_OK);
  ASSERT_TRUE(fsck.GetSuperblockInfo().TestCpFlags(CpFlag::kCpOrphanPresentFlag));

  const block_t orphan_blk_addr =
      fsck.GetSuperblockInfo().StartCpAddr() + 1 + fsck.GetSuperblockInfo().GetNumCpPayload();
  BlockBuffer<OrphanBlock> orphan_block;
  ASSERT_EQ(fsck.ReadBlock(orphan_block.get(), orphan_blk_addr), ZX_OK);
  orphan_block->entry_count = kOrphansPerBlock + 1;
  ASSERT_EQ(fsck.WriteBlock(orphan_block.get(), orphan_blk_addr), ZX_OK);

  EXPECT_EQ(fsck.DoFsck(), ZX_ERR_INTERNAL);
}

TEST(FsckTest, OrphanNodesWithCpPayload) {
  F2fsTestEnv env({.mount = false, .fsck_on_exit = false});
  zx::result superblock = LoadSuperblock(env.device());
  ASSERT_TRUE(superblock.is_ok());
  const block_t cp_blkaddr = superblock->cp_blkaddr;

  // Configure cp_payload = 1 so CheckOrphanNodes must subtract cp_payload when computing the
  // orphan block count (cp_pack_start_sum - 1 - cp_payload == 0 orphan blocks).
  superblock->cp_payload = 1u;
  BlockBuffer sb_block;
  memcpy(sb_block.bytes().subspan<kSuperOffset, sizeof(Superblock)>().data(),
         superblock.value().get(), sizeof(Superblock));
  ASSERT_EQ(env.device().Writeblk(kSuperblockStart, sb_block.get()), ZX_OK);
  ASSERT_EQ(env.device().Writeblk(kSuperblockStart + 1, sb_block.get()), ZX_OK);

  FsckWorker fsck(env.TakeDevice(), FsckOptions{.repair = false});
  ASSERT_EQ(fsck.GetValidSuperblock(), ZX_OK);

  BlockBuffer<Checkpoint> checkpoint;
  ASSERT_EQ(fsck.ReadBlock(checkpoint.get(), cp_blkaddr), ZX_OK);
  // Shift the checkpoint pack contents by 1 block to make room for the extra SIT bitmap payload
  // block, keeping 0 orphan blocks while setting kCpOrphanPresentFlag.
  const block_t old_start_sum = checkpoint->cp_pack_start_sum;
  const block_t old_total = checkpoint->cp_pack_total_block_count;
  const block_t summary_count = old_total - old_start_sum - 1;
  std::vector<BlockBuffer<>> summaries(summary_count);
  for (block_t i = 0; i < summary_count; ++i) {
    ASSERT_EQ(fsck.ReadBlock(summaries[i].get(), cp_blkaddr + old_start_sum + i), ZX_OK);
  }
  BlockBuffer<> extra_sit_bitmap;
  memcpy(extra_sit_bitmap.get(), checkpoint->sit_nat_version_bitmap,
         checkpoint->sit_ver_bitmap_bytesize);
  // Move NAT bitmap to the beginning of sit_nat_version_bitmap when cp_payload > 0.
  memmove(checkpoint->sit_nat_version_bitmap,
          checkpoint->sit_nat_version_bitmap + checkpoint->sit_ver_bitmap_bytesize,
          checkpoint->nat_ver_bitmap_bytesize);
  ASSERT_EQ(fsck.WriteBlock(extra_sit_bitmap.get(), cp_blkaddr + 1), ZX_OK);

  ASSERT_FALSE(checkpoint->ckpt_flags & static_cast<uint32_t>(CpFlag::kCpCompactSumFlag));
  checkpoint->ckpt_flags |= static_cast<uint32_t>(CpFlag::kCpOrphanPresentFlag);
  checkpoint->cp_pack_start_sum = old_start_sum + 1;
  checkpoint->cp_pack_total_block_count = old_total + 1;
  // Write an out-of-bounds orphan entry_count (1021 == 0x000003fd) at offsetof(OrphanBlock,
  // entry_count) (bytes 4088..4091) in the first summary block so misinterpreting it as an
  // OrphanBlock fails loudly. Byte 4091 is SummaryFooter::entry_type, which stays 0x00
  // (kSumTypeData) because the high byte of kOrphansPerBlock + 1 is 0.
  const Le32 bad_entry_count = kOrphansPerBlock + 1;
  memcpy(summaries[0].get<uint8_t>() + offsetof(OrphanBlock, entry_count), &bad_entry_count,
         sizeof(bad_entry_count));
  for (block_t i = 0; i < summary_count; ++i) {
    ASSERT_EQ(fsck.WriteBlock(summaries[i].get(), cp_blkaddr + checkpoint->cp_pack_start_sum + i),
              ZX_OK);
  }
  ASSERT_NO_FATAL_FAILURE(WriteCheckpoint(fsck, checkpoint, cp_blkaddr));

  // If CheckOrphanNodes did not subtract cp_payload, it would read the first summary block as an
  // OrphanBlock instead of seeing 0 orphan blocks.
  ASSERT_EQ(fsck.DoMount(), ZX_OK);
  ASSERT_EQ(fsck.DoFsck(), ZX_OK);
}

}  // namespace
}  // namespace f2fs
