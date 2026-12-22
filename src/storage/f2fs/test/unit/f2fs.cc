// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/storage/f2fs/f2fs.h"

#include <limits>

#include <gtest/gtest.h>
#include <safemath/checked_math.h>

#include "src/storage/f2fs/test/unit/test_env.h"
#include "src/storage/lib/block_client/cpp/fake_block_device.h"
#include "unit_lib.h"

namespace f2fs {
namespace {
using Runner = ComponentRunner;

static void WriteSuperblock(const Superblock &sb, BcacheMapper &bc) {
  BlockBuffer block;
  memcpy(block.bytes().subspan<kSuperOffset, sizeof(Superblock)>().data(), &sb, sizeof(Superblock));
  bc.Writeblk(0, block.get());
  bc.Writeblk(1, block.get());
}

TEST(SuperblockTest, ValidateRawSuper) {
  // The test leaves an invalid superblock on the device, so fsck does not run.
  F2fsTestEnv env({.mount = false, .fsck_on_exit = false});
  BcacheMapper *bc = &env.device();
  auto superblock = LoadSuperblock(*bc);
  ASSERT_TRUE(superblock.is_ok());

  // Check exception cases
  BlockBuffer<Superblock> corrupted;
  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->log_sectors_per_block = kDefaultSectorsPerBlock;
  corrupted->log_sectorsize = kMaxLogSectorSize;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->log_sectorsize = kMaxLogSectorSize + 1;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->log_blocksize = kMaxLogSectorSize + 1;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->magic = 0xF2F5FFFF;
  corrupted->log_blocksize = kMaxLogSectorSize + 1;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->segs_per_sec = 0u;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->secs_per_zone = 0u;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->segs_per_sec = 2u;
  corrupted->segment_count_main = 5u;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->segs_per_sec = 1u;
  corrupted->segment_count_main = 5u;
  corrupted->section_count = 4u;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->log_blocks_per_seg = kDefaultLogBlocksPerSegment + 1;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->log_blocks_per_seg = kDefaultLogBlocksPerSegment - 1;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  // Check bitmap size exceeding checkpoint capacity when cp_payload == 0
  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->cp_payload = 0;
  corrupted->segment_count_sit = 2000u;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  // Check bitmap size exceeding cp_payload capacity when cp_payload > 0
  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->cp_payload = 1u;
  corrupted->segment_count_sit = 200u;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  // Check bitmap size exceeding kMaxSitBitmapSize when cp_payload > 0
  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->cp_payload = kMaxCpPayload;
  corrupted->segment_count_sit = 2000u;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  // Check cp_payload exceeding kMaxCpPayload
  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->cp_payload = kMaxCpPayload + 1;
  corrupted->segment_count_sit = 2u;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  // Check 32-bit shift overflow case for segment_count_sit.
  // (0x01000000 / 2 << 9 wraps to 0 in 32-bit math).
  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->cp_payload = 0;
  corrupted->segment_count_sit = 0x01000000u;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  // Check invalid segment_count_ckpt (must be >= 2 for dual checkpoint packs).
  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->segment_count_ckpt = 1u;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  // Check zero segment_count_sit (must be non-zero and at least 2).
  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->segment_count_sit = 0u;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  // Check zero segment_count_nat (must be non-zero and at least 2).
  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->segment_count_nat = 0u;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  // Check zero segment_count_ssa (must be non-zero).
  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->segment_count_ssa = 0u;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  // Check odd segment_count_sit (must have even parity for dual SIT packs).
  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->segment_count_sit = 1u;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  // Check odd segment_count_nat (must have even parity for dual NAT packs).
  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->segment_count_nat = 1u;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  // Check odd segment_count_sit > 1.
  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->segment_count_sit = 3u;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  // Check odd segment_count_nat > 1.
  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->segment_count_nat = 3u;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  // Check zero segment_count_main (must be non-zero).
  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->segment_count_main = 0u;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  // Check segment_count equal to segment_count_main (insufficient for metadata).
  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->segment_count = corrupted->segment_count_main;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  // Total segments required exceeds segment_count.
  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->segment_count =
      (corrupted->segment_count_ckpt + corrupted->segment_count_sit + corrupted->segment_count_nat +
       corrupted->segment_count_ssa + corrupted->segment_count_main - 1);
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  // Exact equality between required segments and segment_count is valid.
  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->segment_count =
      (corrupted->segment_count_ckpt + corrupted->segment_count_sit + corrupted->segment_count_nat +
       corrupted->segment_count_ssa + corrupted->segment_count_main);
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_OK);

  // It is valid for segment_count to be greater than the sum of meta and main segments
  // (e.g. when mkfs discards remainder segments not forming a full section).
  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->segment_count = corrupted->segment_count + 1;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_OK);

  // Zero segment_count is invalid.
  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->segment_count = 0u;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  // Integer overflow in metadata segments addition.
  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->segment_count_ssa = std::numeric_limits<uint32_t>::max();
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  // Integer overflow in total segments addition.
  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->segment_count_main = std::numeric_limits<uint32_t>::max() - 10;
  corrupted->section_count = corrupted->segment_count_main;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  // Main segments exceeding SIT capacity and device size (32-bit sit_area_bitmap_size_ wraparound).
  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->segment_count_main = 0x04000001u;
  corrupted->segs_per_sec = 0x04000001u;
  corrupted->section_count = 1u;
  corrupted->segment_count = 0x04000010u;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  // Main segments fitting within SIT capacity but exceeding device block count.
  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->segment_count_main = corrupted->segment_count_main + 1;
  corrupted->section_count = corrupted->segment_count_main / corrupted->segs_per_sec;
  corrupted->segment_count = corrupted->segment_count + 1;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  // Checkpoint block address wrapping 32-bit block_t.
  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->cp_blkaddr = std::numeric_limits<block_t>::max() - 10;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  // SIT block address wrapping 32-bit block_t and exceeding device bounds.
  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->sit_blkaddr = std::numeric_limits<block_t>::max() - 10;
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);

  std::memcpy(corrupted.get(), (*superblock).get(), sizeof(Superblock));
  corrupted->sit_blkaddr = static_cast<block_t>(bc->Maxblk());
  WriteSuperblock(*corrupted, *bc);
  ASSERT_EQ(LoadSuperblock(*bc).status_value(), ZX_ERR_INVALID_ARGS);
}

TEST(SuperblockTest, ValidateRawSuperFvmCeilingAndSitCapacity) {
  // FakeBlockDevice whose VolumeGetInfo simulates an FVM volume with a large non-shrinking slice
  // ceiling (30,000 segments) while current free+partition slices are only 30 segments.
  class CeilingFvmBlockDevice : public block_client::FakeBlockDevice {
   public:
    CeilingFvmBlockDevice(uint64_t block_count, uint32_t block_size)
        : FakeBlockDevice(block_count, block_size) {}
    zx_status_t VolumeGetInfo(
        fuchsia_storage_block::wire::VolumeManagerInfo *out_manager_info,
        fuchsia_storage_block::wire::VolumeInfo *out_volume_info) const final {
      *out_manager_info = {
          .slice_size = kDefaultSegmentSize,
          .slice_count = 40,
          .assigned_slice_count = 32,
          .maximum_slice_count = 40000,
      };
      *out_volume_info = {
          .partition_slice_count = 22,
          .slice_limit = 30000,
      };
      return ZX_OK;
    }
    zx_status_t VolumeExtend(uint64_t offset, uint64_t length) final { return ZX_OK; }
  };

  F2fsTestEnv env({.mount = false, .fsck_on_exit = false});
  zx::result base_sb = LoadSuperblock(env.device());
  ASSERT_TRUE(base_sb.is_ok());

  auto fvm_dev = std::make_unique<CeilingFvmBlockDevice>(kDefaultSectorCount, kDefaultSectorSize);
  zx::result bc_or = CreateBcacheMapper(std::move(fvm_dev), false);
  ASSERT_TRUE(bc_or.is_ok());
  BcacheMapper &bc = **bc_or;
  ASSERT_EQ(bc.Maxblk(), 30u * kDefaultBlocksPerSegment);
  ASSERT_EQ(bc.MaxVolumeBlocks(), 30000u * kDefaultBlocksPerSegment);

  // Main area exceeding current Maxblk() (30 segs) due to sibling FVM usage, but within the
  // non-shrinking volume ceiling (30,000 segs) and SIT capacity (28,160 segs), must succeed.
  BlockBuffer<Superblock> sb;
  std::memcpy(sb.get(), (*base_sb).get(), sizeof(Superblock));
  sb->segment_count_main = 35u;
  sb->segs_per_sec = 1u;
  sb->section_count = 35u;
  sb->segment_count = sb->segment_count_ckpt + sb->segment_count_sit + sb->segment_count_nat +
                      sb->segment_count_ssa + sb->segment_count_main;
  WriteSuperblock(*sb, bc);
  EXPECT_EQ(LoadSuperblock(bc).status_value(), ZX_OK);

  // Main area within MaxVolumeBlocks() (30,000 segs) but exceeding SIT entry capacity
  // ((segment_count_sit / 2) * blocks_per_seg * kSitEntryPerBlock = 28,160 segs) must fail.
  const uint32_t max_sit_segs =
      (sb->segment_count_sit / 2) * kDefaultBlocksPerSegment * kSitEntryPerBlock;
  sb->segment_count_main = max_sit_segs + 1;
  sb->section_count = sb->segment_count_main;
  sb->segment_count = sb->segment_count_ckpt + sb->segment_count_sit + sb->segment_count_nat +
                      sb->segment_count_ssa + sb->segment_count_main;
  WriteSuperblock(*sb, bc);
  EXPECT_EQ(LoadSuperblock(bc).status_value(), ZX_ERR_INVALID_ARGS);

  // Main area exceeding MaxVolumeBlocks() (30,000 segs) must fail even when SIT capacity is huge.
  sb->segment_count_sit = 4u;
  sb->segment_count_main = 30001u;
  sb->section_count = sb->segment_count_main;
  sb->segment_count = sb->segment_count_ckpt + sb->segment_count_sit + sb->segment_count_nat +
                      sb->segment_count_ssa + sb->segment_count_main;
  WriteSuperblock(*sb, bc);
  EXPECT_EQ(LoadSuperblock(bc).status_value(), ZX_ERR_INVALID_ARGS);
}

TEST(SuperblockTest, GetValidCheckpoint) {
  F2fsTestEnv env({.mount = false});

  // Create a vfs object for unit tests.
  auto vfs_or = Runner::CreateRunner(env.loop().dispatcher());
  ZX_ASSERT(vfs_or.is_ok());
  std::unique_ptr<F2fs> fs = std::make_unique<F2fs>(env.loop().dispatcher(), env.TakeDevice(),
                                                    MountOptions{}, (*vfs_or).get());

  auto superblock = LoadSuperblock(fs->GetBc());
  ASSERT_TRUE(superblock.is_ok());
  superblock->cp_blkaddr = superblock->cp_blkaddr + 2;
  // Check GetValidCheckpoint exception case
  ASSERT_EQ(fs->LoadSuper(std::move(*superblock)), ZX_ERR_INVALID_ARGS);

  fs->GetVCache().Reset();
  fs->Reset();
}

TEST(SuperblockTest, ValidateCkpt) {
  F2fsTestEnv env({.mount = false});

  // Create a vfs object for unit tests.
  auto vfs_or = Runner::CreateRunner(env.loop().dispatcher());
  ZX_ASSERT(vfs_or.is_ok());
  std::unique_ptr<F2fs> fs = std::make_unique<F2fs>(env.loop().dispatcher(), env.TakeDevice(),
                                                    MountOptions{}, (*vfs_or).get());

  // Check ValidateCkpt exception case
  auto superblock = LoadSuperblock(fs->GetBc());
  ASSERT_TRUE(superblock.is_ok());
  superblock->segment_count_nat = 0;
  ASSERT_EQ(fs->LoadSuper(std::move(*superblock)), ZX_ERR_BAD_STATE);

  superblock = LoadSuperblock(fs->GetBc());
  ASSERT_TRUE(superblock.is_ok());
  superblock->segment_count = 0;
  ASSERT_EQ(fs->LoadSuper(std::move(*superblock)), ZX_ERR_BAD_STATE);

  fs->GetVCache().Reset();
  fs->Reset();
}

TEST(SuperblockTest, Reset) {
  F2fsTestEnv env({.mount = false});

  // Create a vfs object for unit tests.
  auto vfs_or = Runner::CreateRunner(env.loop().dispatcher());
  ZX_ASSERT(vfs_or.is_ok());
  std::unique_ptr<F2fs> fs = std::make_unique<F2fs>(env.loop().dispatcher(), env.TakeDevice(),
                                                    MountOptions{}, (*vfs_or).get());

  auto superblock = LoadSuperblock(fs->GetBc());
  ASSERT_TRUE(superblock.is_ok());
  ASSERT_EQ(fs->LoadSuper(std::move(*superblock)), ZX_OK);
  fs->GetVCache().Reset();

  ASSERT_TRUE(fs->IsValid());
  fs->Reset();
  ASSERT_FALSE(fs->IsValid());
  ASSERT_TRUE(fs->GetRootVnode().is_error());

  superblock = LoadSuperblock(fs->GetBc());
  ASSERT_TRUE(superblock.is_ok());
  ASSERT_EQ(fs->LoadSuper(std::move(*superblock)), ZX_OK);
  fs->GetVCache().Reset();

  ASSERT_TRUE(fs->IsValid());
  fs->Reset();
  ASSERT_FALSE(fs->IsValid());
}

TEST(F2fsTest, TakeBc) {
  F2fsTestEnv env({.mount = false});
  BcacheMapper *bcache_ptr = &env.device();

  // Create a vfs object for unit tests.
  auto vfs_or = Runner::CreateRunner(env.loop().dispatcher());
  ASSERT_TRUE(vfs_or.is_ok());
  auto fs_or = F2fs::Create(nullptr, env.TakeDevice(), MountOptions{}, (*vfs_or).get());
  ASSERT_TRUE(fs_or.is_ok());
  std::unique_ptr<F2fs> fs = std::move(*fs_or);
  ASSERT_TRUE(fs->IsValid());
  ASSERT_EQ(&fs->GetBc(), bcache_ptr);

  fs->Sync();
  fs->PutSuper();
  auto bc_or = fs->TakeBc();
  ASSERT_TRUE(bc_or.is_ok());
  ASSERT_TRUE(fs->TakeBc().is_error());
  ASSERT_FALSE(fs->IsValid());
  ASSERT_EQ(bc_or.value().get(), bcache_ptr);
}

TEST(F2fsTest, BlockBuffer) {
  BlockBuffer block;
  uint8_t data[kBlockSize];
  memset(data, 0xaa, kBlockSize);
  memcpy(block.get(), data, kBlockSize);
  ASSERT_EQ(memcmp(block.get(), data, kBlockSize), 0);

  BlockBuffer block2(block);
  ASSERT_EQ(memcmp(block2.get(), data, kBlockSize), 0);
  memset(block2.get(), 0xbb, kBlockSize);

  block = block2;
  ASSERT_EQ(memcmp(block.get(), block2.get(), kBlockSize), 0);
}

TEST(F2fsTest, GetFilesystemInfo) {
  F2fsTestEnv env;
  F2fs *fs = &env.fs();

  auto &sb_info = fs->GetSuperblockInfo();
  auto info_or = fs->GetFilesystemInfo();
  ASSERT_TRUE(info_or.is_ok());
  auto info = info_or.value();

  ASSERT_EQ(info.block_size, kBlockSize);
  ASSERT_EQ(info.max_filename_size, kMaxNameLen);
  ASSERT_EQ(info.fs_type, fuchsia_fs::VfsType::kF2Fs);
  ASSERT_EQ(info.total_bytes, sb_info.GetTotalBlockCount() * kBlockSize);
  ASSERT_EQ(info.used_bytes, sb_info.GetValidBlockCount() * kBlockSize);
  ASSERT_EQ(info.total_nodes, sb_info.GetMaxNodeCount());
  ASSERT_EQ(info.used_nodes, sb_info.GetValidInodeCount());
  ASSERT_EQ(info.name, "f2fs");

  // Check type conversion
  block_t tmp_user_block_count = sb_info.GetTotalBlockCount();
  block_t tmp_valid_block_count = sb_info.GetValidBlockCount();

  constexpr uint64_t LARGE_BLOCK_COUNT = 26214400;  // 100GB

  sb_info.SetTotalBlockCount(LARGE_BLOCK_COUNT);
  sb_info.SetValidBlockCount(LARGE_BLOCK_COUNT);

  info_or = fs->GetFilesystemInfo();
  ASSERT_TRUE(info_or.is_ok());
  info = info_or.value();

  ASSERT_EQ(info.total_bytes, LARGE_BLOCK_COUNT * kBlockSize);
  ASSERT_EQ(info.used_bytes, LARGE_BLOCK_COUNT * kBlockSize);

  sb_info.SetTotalBlockCount(tmp_user_block_count);
  sb_info.SetValidBlockCount(tmp_valid_block_count);
  // The block counts are back to the original ones, so fsck passes when |env| goes out of scope.
}

using StorageTest = F2fsTest;

TEST_F(StorageTest, LargeIOs) {
  // Create a fake block for test
  auto device =
      std::make_unique<block_client::FakeBlockDevice>(block_client::FakeBlockDevice::Config{
          .block_count = kDefaultSectorCount / kDefaultSectorsPerBlock, .block_size = kBlockSize});
  zx::result block_or = CreateBcacheMapper(std::move(device), true);
  ASSERT_TRUE(block_or.is_ok());

  // Create |reader_| and |writer | based on the fake block
  std::unique_ptr<StorageBufferPool> buffer_pool = std::make_unique<StorageBufferPool>(&**block_or);
  size_t large_buffer_size = buffer_pool->GetLargeBufferSize();

  ASSERT_TRUE(kDefaultSectorCount / kDefaultSectorsPerBlock > large_buffer_size * 2);

  std::unique_ptr<Reader> reader_ = std::make_unique<Reader>(std::move(buffer_pool));
  std::unique_ptr<Writer> writer_ =
      std::make_unique<Writer>(std::make_unique<StorageBufferPool>(&**block_or));

  // Use meta vnode for test as we need Pages using discardable vmo
  VnodeF2fs &vnode = fs().GetMetaVnode();
  std::vector<block_t> addrs;
  PageList pages;

  // Write twice as many Pages as |large_buffer_size|
  size_t num_pages = large_buffer_size * 2;
  for (block_t i = 1; i <= num_pages; ++i) {
    LockedPage page;
    vnode.GrabLockedPage(i, &page);
    page->ClearUptodate();
    page.Zero();
    *page->GetAddress<block_t>() = i;
    page.SetWriteback(i);
    pages.push_back(page.release());
  }
  sync_completion_t completion;
  writer_->ScheduleWriteBlocks(&completion, std::move(pages), true);
  ASSERT_TRUE(sync_completion_wait(&completion, zx::sec(kWriteTimeOut).get()) == ZX_OK);

  // Reset Pages
  std::vector<LockedPage> locked_pages;
  for (block_t i = 1; i <= num_pages; ++i) {
    LockedPage page;
    vnode.GrabLockedPage(i, &page);
    page->ClearUptodate();
    ASSERT_EQ(*page->GetAddress<block_t>(), i);
    page.Zero();
    locked_pages.push_back(std::move(page));
    addrs.push_back(i);
  }

  // Verify and reset read Pages
  ASSERT_TRUE(reader_->ReadBlocks(locked_pages, addrs).is_ok());
  block_t i = 0;
  for (auto &page : locked_pages) {
    ASSERT_TRUE(page->IsUptodate());
    ASSERT_EQ(*page->GetAddress<block_t>(), addrs[i++]);
    page.Zero();
    page->ClearUptodate();
  }

  zx::vmo read_vmo;
  zx_vaddr_t paddr;
  // Verify and reset read vmo
  ASSERT_EQ(zx::vmo::create(num_pages * Page::Size(), 0, &read_vmo), ZX_OK);
  ASSERT_EQ(zx::vmar::root_self()->map(ZX_VM_PERM_READ | ZX_VM_PERM_WRITE, 0, read_vmo, 0,
                                       num_pages * Page::Size(), &paddr),
            ZX_OK);
  ASSERT_TRUE(reader_->ReadBlocks(read_vmo, addrs).is_ok());
  for (block_t i = 0; i < num_pages; ++i) {
    zx_vaddr_t target = paddr + (i * Page::Size());
    ASSERT_EQ(*reinterpret_cast<size_t *>(target), addrs[i]);
    *reinterpret_cast<size_t *>(target) = 0U;
  }

  // The below Pages should not be read.
  // In case that a page is invalidated
  addrs[0] = kNullAddr;
  addrs[num_pages * 2 / 3] = kNullAddr;

  // In case that a page is not alloated addr.
  addrs[num_pages / 3] = kNewAddr;
  locked_pages[num_pages / 3]->SetUptodate();

  // In case that a page is already uptodate
  locked_pages[num_pages - 1]->SetUptodate();

  // Verify read Pages
  ASSERT_TRUE(reader_->ReadBlocks(locked_pages, addrs).is_ok());
  ASSERT_TRUE(reader_->ReadBlocks(read_vmo, addrs).is_ok());
  for (block_t i = 0; i < num_pages; ++i) {
    LockedPage &page = locked_pages[i];
    zx_vaddr_t target = paddr + (i * Page::Size());
    if (!IsValidBlockAddr(addrs[i])) {
      ASSERT_EQ(*page->GetAddress<block_t>(), 0U);
      ASSERT_EQ(page->IsUptodate(), addrs[i] == kNewAddr);
      ASSERT_EQ(*reinterpret_cast<size_t *>(target), 0U);
    } else if (i == num_pages - 1) {
      ASSERT_TRUE(page->IsUptodate());
      ASSERT_EQ(*page->GetAddress<block_t>(), 0U);
    } else {
      ASSERT_TRUE(page->IsUptodate());
      ASSERT_EQ(*page->GetAddress<block_t>(), addrs[i]);
      ASSERT_EQ(*reinterpret_cast<size_t *>(target), addrs[i]);
    }
    page->ClearUptodate();
  }

  ASSERT_EQ(zx::vmar::root_self()->unmap(paddr, num_pages * Page::Size()), ZX_OK);
}

}  // namespace
}  // namespace f2fs
