// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/zircon-internal/thread_annotations.h>

#include <algorithm>
#include <random>

#include <gtest/gtest.h>

#include "src/storage/f2fs/f2fs.h"
#include "src/storage/f2fs/test/unit/test_env.h"
#include "src/storage/f2fs/test/unit/unit_lib.h"
#include "src/storage/lib/block_client/cpp/fake_block_device.h"
#include "src/storage/lib/vfs/cpp/shared_mutex.h"

namespace f2fs {
namespace {

constexpr uint32_t kFileBlocks = kDefaultBlocksPerSegment;
class GcTest : public F2fsTest {
 protected:
  // GcTest should run with MountOption::kForceLfs set.
  GcTest() : F2fsTest(TestEnvOptions{}.SetMountOption(MountOption::kForceLfs, 1)) {}
};

// It runs GC with the lock that F2fs::StartGc() requires.
zx::result<uint32_t> StartGc(F2fs &fs, uint32_t needed = 0) {
  std::lock_guard lock(f2fs::GetGlobalLock());
  return fs.StartGc(needed);
}

std::vector<fbl::RefPtr<File>> MakeGcTriggerCondition(F2fsTestEnv &env,
                                                      uint32_t invalidate_ratio = 25,
                                                      bool sync = true) {
  F2fs &fs = env.fs();
  fs.GetSegmentManager().DisableFgGc();
  std::vector<fbl::RefPtr<File>> files;
  uint32_t count = 0;
  // Create files until it runs out of space.
  while (true) {
    if (fs.GetSegmentManager().HasNotEnoughFreeSecs(0, kFileBlocks)) {
      break;
    }
    std::string file_name = std::to_string(count++);
    TestFile file = env.root().CreateFile(file_name);
    if (!file) {
      break;
    }
    std::array<char, Page::Size()> buf;
    f2fs_hash_t hash = DentryHash(file_name);
    std::memcpy(buf.data(), &hash, sizeof(hash));
    for (uint32_t i = 0; i < kFileBlocks; ++i) {
      file.Append(buf.data(), buf.size());
    }
    file->Writeback(true, true);
    files.push_back(fbl::RefPtr<File>(file.get()));
    file.Close();
    fs.SyncFs();
  }

  // Truncate files to make dirty segments each of which has |invalidate_ratio| of invalid blocks.
  const uint64_t truncate_size = kFileBlocks * (100 - invalidate_ratio) / 100;
  for (auto &file : files) {
    file->Truncate(truncate_size * Page::Size());
  }
  if (sync) {
    fs.SyncFs();
  }
  fs.GetSegmentManager().EnableFgGc();
  return files;
}

TEST_F(GcTest, SsrWithoutGc) {
  fs().GetSuperblockInfo().ClearOpt(MountOption::kForceLfs);
  TestFile test_file = root().CreateFile("test");
  ASSERT_TRUE(test_file);
  std::array<uint8_t, kBlockSize> buf;
  size_t num_blocks = 0;
  size_t out;
  // Append |test_file| until the out of space
  while (true) {
    zx_status_t ret = test_file.Write(buf.data(), sizeof(buf), num_blocks * sizeof(buf), &out);
    if (ret == ZX_OK) {
      LockedPage page;
      zx_status_t ret = test_file->GrabLockedPage(num_blocks, &page);
      ASSERT_EQ(ret, ZX_OK);
      ASSERT_TRUE(page->IsDirty());
      ++num_blocks;
      continue;
    }
    ASSERT_EQ(ret, ZX_ERR_NO_SPACE);
    break;
  }
  size_t before = fs().GetGcRuns();
  ASSERT_EQ(test_file->GetSize(), num_blocks * sizeof(buf));
  test_file->SyncFile();
  // 4KiB Rand W. & fsync() for 10 * the size of |test_file|
  for (uint32_t j = 0; j < 10; ++j) {
    srand(j);
    for (size_t i = 0; i < num_blocks; ++i) {
      size_t index = rand() % num_blocks;
      buf[0] = static_cast<uint8_t>(index + j);
      zx_status_t ret = test_file.Write(buf.data(), sizeof(buf), index * sizeof(buf), &out);
      ASSERT_EQ(ret, ZX_OK);
      test_file->SyncFile();
      {
        auto pages = test_file->FindLockedPages(index, index + 1);
        ASSERT_EQ(pages.size(), 1U);
      }
      ASSERT_EQ(test_file.Read(buf.data(), sizeof(buf), index * sizeof(buf), &out), ZX_OK);
      ASSERT_EQ(buf[0], static_cast<uint8_t>(index + j)) << index << " of " << num_blocks;
    }
  }
  // GC should not run during the test
  ASSERT_EQ(before, fs().GetGcRuns());
  test_file.Close();
}

TEST_F(GcTest, TruncateAndLargeFsync) {
  fs().GetSuperblockInfo().ClearOpt(MountOption::kForceLfs);
  TestFile test_file = root().CreateFile("test");
  ASSERT_TRUE(test_file);
  std::array<uint8_t, kBlockSize> buf;
  size_t num_blocks = 0;
  size_t out;
  // Append |test_file| until the out of space
  while (true) {
    zx_status_t ret = test_file.Write(buf.data(), sizeof(buf), num_blocks * sizeof(buf), &out);
    if (ret == ZX_OK) {
      LockedPage page;
      zx_status_t ret = test_file->GrabLockedPage(num_blocks, &page);
      ASSERT_EQ(ret, ZX_OK);
      ASSERT_TRUE(page->IsDirty());
      ++num_blocks;
      continue;
    }
    ASSERT_EQ(ret, ZX_ERR_NO_SPACE);
    break;
  }
  ASSERT_EQ(test_file->GetSize(), num_blocks * sizeof(buf));
  test_file->SyncFile();
  // 4KiB Rand W. & fsync() for 10 * the size of |test_file|
  for (uint32_t j = 1; j <= 10; ++j) {
    for (size_t i = 0; i < num_blocks; ++i) {
      zx_status_t ret = test_file.Write(buf.data(), sizeof(buf), i * sizeof(buf), &out);
      ASSERT_EQ(ret, ZX_OK);
    }
    test_file->Truncate((num_blocks - j) * kBlockSize);
    test_file->SyncFile();
  }

  test_file.Close();
}

TEST_F(GcTest, CpError) {
  fs().GetSuperblockInfo().SetCpFlags(CpFlag::kCpErrorFlag);
  auto result = StartGc(fs());
  ASSERT_TRUE(result.is_error());
  ASSERT_EQ(result.error_value(), ZX_ERR_BAD_STATE);
}

TEST_F(GcTest, CheckpointDiskReadFailOnGc) {
  env_.DisableFsck();

  constexpr uint32_t kInvalidRatio = 5;
  auto files = MakeGcTriggerCondition(env_, 5, false);

  auto hook = [](const BlockFifoRequest &_req, const zx::vmo *_vmo) { return ZX_ERR_PEER_CLOSED; };
  DeviceTester::SetHook(&fs(), hook);
  size_t to_secure = files.size() * kFileBlocks * kInvalidRatio / 100;
  ASSERT_EQ(StartGc(fs(), safemath::checked_cast<uint32_t>(to_secure)).error_value(),
            ZX_ERR_PEER_CLOSED);
  ASSERT_TRUE(fs().GetSuperblockInfo().TestCpFlags(CpFlag::kCpErrorFlag));

  DeviceTester::SetHook(&fs(), nullptr);
}

TEST_F(GcTest, CheckpointDiskReadFailOnGcPreFree) TA_NO_THREAD_SAFETY_ANALYSIS {
  env_.DisableFsck();

  auto hook = [](const BlockFifoRequest &_req, const zx::vmo *_vmo) { return ZX_ERR_PEER_CLOSED; };

  uint32_t prefree_segno = fs().GetSegmentManager().CURSEG_I(CursegType::kCursegWarmData)->segno;
  constexpr uint32_t kInvalidRatio = 100;
  MakeGcTriggerCondition(env_, kInvalidRatio, false);

  fs().GetSegmentManager().LocateDirtySegment(prefree_segno + 1, DirtyType::kPre);

  DeviceTester::SetHook(&fs(), hook);
  ASSERT_EQ(StartGc(fs()).error_value(), ZX_ERR_PEER_CLOSED);

  DeviceTester::SetHook(&fs(), nullptr);
}

TEST_F(GcTest, PageColdData) TA_NO_THREAD_SAFETY_ANALYSIS {
  fs().GetSegmentManager().DisableFgGc();
  TestFile test_file = root().CreateFile("test_file");
  ASSERT_TRUE(test_file);

  char buf[Page::Size()] = {
      0,
  };
  test_file.Append(buf, sizeof(buf));
  test_file->SyncFile();

  MakeGcTriggerCondition(env_, 10);
  fs().GetSegmentManager().DisableFgGc();

  // Get old block address.
  zx::result old_addrs_or = test_file->FindAddresses(0, 1);
  ASSERT_TRUE(old_addrs_or.is_ok());

  {
    fs::SharedLock lock(f2fs::GetGlobalLock());
    auto pages_or = test_file->WriteBegin(0, kBlockSize);
    ASSERT_TRUE(pages_or.is_ok());
    ASSERT_TRUE(pages_or->front()->IsDirty());
  }
  // If kPageColdData flag is not set, allocate its block on warm data segments.
  auto expected = fs().GetSegmentManager().NextFreeBlkAddr(CursegType::kCursegWarmData);
  ASSERT_EQ(test_file->Writeback(true, true), 1UL);
  zx::result new_addrs_or = test_file->FindAddresses(0, 1);
  ASSERT_TRUE(new_addrs_or.is_ok());
  ASSERT_EQ(expected, new_addrs_or->front());

  {
    fs::SharedLock lock(f2fs::GetGlobalLock());
    auto pages_or = test_file->WriteBegin(0, kBlockSize);
    ASSERT_TRUE(pages_or.is_ok());
    ASSERT_TRUE(pages_or->front()->IsDirty());
    pages_or->front()->SetColdData();
  }
  // If kPageColdData flag is set, allocate its block on cold data segments.
  expected = fs().GetSegmentManager().NextFreeBlkAddr(CursegType::kCursegColdData);
  ASSERT_EQ(test_file->Writeback(true, true), 1UL);
  new_addrs_or = test_file->FindAddresses(0, 1);
  ASSERT_TRUE(new_addrs_or.is_ok());
  ASSERT_EQ(new_addrs_or->front(), expected);
  {
    LockedPage data_page;
    ASSERT_EQ(test_file->GrabLockedPage(0, &data_page), ZX_OK);
    ASSERT_FALSE(data_page->IsColdData());
  }

  test_file.Close();
}

TEST_F(GcTest, OrphanFileGc) {
  DirtySeglistInfo *dirty_info = &fs().GetSegmentManager().GetDirtySegmentInfo();
  FreeSegmapInfo *free_info = &fs().GetSegmentManager().GetFreeSegmentInfo();

  TestFile file = root().CreateFile("test");
  ASSERT_TRUE(file);

  uint8_t buffer[kBlockSize] = {
      0xAA,
  };
  file.Append(buffer, kBlockSize);
  file->Writeback(true, true);

  fs().GetSegmentManager().AllocateNewSegments();
  fs().SyncFs();

  zx::result addrs_or = file->FindAddresses(0, 1);
  ASSERT_TRUE(addrs_or.is_ok());

  // gc target segno
  auto target_segno = fs().GetSegmentManager().GetSegmentNumber(addrs_or->front());

  // Check victim seg is dirty
  ASSERT_TRUE(dirty_info->dirty_segmap[static_cast<int>(DirtyType::kDirty)].GetOne(target_segno));
  ASSERT_TRUE(free_info->free_segmap.GetOne(target_segno));

  // Unlink |file| while keeping open
  root().DeleteFile("test");

  fbl::RefPtr<fs::Vnode> deleted;
  ASSERT_EQ(root()->Lookup("test", &deleted), ZX_ERR_NOT_FOUND);

  // Do gc
  ASSERT_EQ(GcTester::DoGarbageCollect(fs().GetSegmentManager(), target_segno, GcType::kFgGc),
            ZX_OK);

  // It should be able to keep blocks even after gc.
  ASSERT_EQ(file->GetBlockCount(), 1U);
  ASSERT_EQ(root()->Lookup("test", &deleted), ZX_ERR_NOT_FOUND);

  // Check victim seg is clean
  ASSERT_FALSE(dirty_info->dirty_segmap[static_cast<int>(DirtyType::kDirty)].GetOne(target_segno));

  // Check if the paged vmo keeps data
  uint8_t read[kBlockSize] = {
      0,
  };
  file.ReadAt(read, sizeof(read), 0);
  ASSERT_EQ(std::memcmp(buffer, read, sizeof(read)), 0);

  file.Close();

  ASSERT_EQ(root()->Lookup("test", &deleted), ZX_ERR_NOT_FOUND);
}

// It gets the summary block of |segno|. The block stays in the cache of meta pages as long as the
// returned page is alive, so that GC reads what a test writes to the page.
fbl::RefPtr<Page> GetSummaryPage(F2fs &fs, uint32_t segno) {
  LockedPage page;
  ZX_ASSERT(fs.GetSegmentManager().GetSumPage(segno, &page) == ZX_OK);
  return page.CopyRefPtr();
}

TEST_F(GcTest, InvalidSummaryOfDataBlock) {
  SegmentManager &segment_manager = fs().GetSegmentManager();
  TestFile file = root().CreateFile("test");
  ASSERT_TRUE(file);

  // Write two blocks to different segments.
  constexpr size_t kBlocks = 2;
  uint8_t buffer[kBlockSize] = {
      0xAA,
  };
  for (size_t i = 0; i < kBlocks; ++i) {
    file.Append(buffer, kBlockSize);
    file->Writeback(true, true);
    segment_manager.AllocateNewSegments();
  }
  fs().SyncFs();

  zx::result addrs = file->FindAddresses(0, kBlocks);
  ASSERT_TRUE(addrs.is_ok());
  const uint32_t segno = segment_manager.GetSegmentNumber(addrs->front());
  ASSERT_NE(segno, segment_manager.GetSegmentNumber(addrs->back()));

  // The summary entry of the first block.
  fbl::RefPtr<Page> summary_page = GetSummaryPage(fs(), segno);
  Summary &summary = summary_page->GetAddress<SummaryBlock>()
                         ->entries[addrs->front() - segment_manager.StartBlock(segno)];
  const Summary valid_summary = summary;

  // GC does not move a block when the node of its summary entry has a different version, or
  // points to another block at the offset of the entry.
  Summary invalid_version = valid_summary;
  ++invalid_version.version;
  Summary invalid_offset = valid_summary;
  invalid_offset.ofs_in_node = CpuToLe(uint16_t{1});
  for (const Summary &invalid_summary : {invalid_version, invalid_offset}) {
    summary = invalid_summary;
    EXPECT_EQ(GcTester::DoGarbageCollect(segment_manager, segno, GcType::kFgGc), ZX_ERR_BAD_STATE);
    summary = valid_summary;

    zx::result addrs_after_gc = file->FindAddresses(0, kBlocks);
    ASSERT_TRUE(addrs_after_gc.is_ok());
    ASSERT_EQ(*addrs_after_gc, *addrs);
  }

  // GC moves the block with the valid summary entry.
  ASSERT_EQ(GcTester::DoGarbageCollect(segment_manager, segno, GcType::kFgGc), ZX_OK);
  zx::result addrs_after_gc = file->FindAddresses(0, kBlocks);
  ASSERT_TRUE(addrs_after_gc.is_ok());
  ASSERT_NE(addrs_after_gc->front(), addrs->front());
  ASSERT_EQ(addrs_after_gc->back(), addrs->back());
}

TEST_F(GcTest, InvalidSummaryOfNodeBlock) {
  SegmentManager &segment_manager = fs().GetSegmentManager();
  NodeManager &node_manager = fs().GetNodeManager();
  TestFile file = root().CreateFile("test");
  ASSERT_TRUE(file);
  // Write node blocks until the segment that has the inode block of |file| is full, so that f2fs
  // writes its summary block to SSA.
  for (uint32_t i = 0; i < kDefaultBlocksPerSegment; ++i) {
    root().CreateChild(S_IFREG, std::to_string(i));
  }
  fs().SyncFs();

  NodeInfo file_node, root_node;
  ASSERT_EQ(node_manager.GetNodeInfo(file->Ino(), file_node), ZX_OK);
  ASSERT_EQ(node_manager.GetNodeInfo(root()->Ino(), root_node), ZX_OK);
  const uint32_t segno = segment_manager.GetSegmentNumber(file_node.blk_addr);
  ASSERT_NE(segno, segment_manager.GetSegmentNumber(root_node.blk_addr));

  // The summary entry of the inode block of |file|.
  fbl::RefPtr<Page> summary_page = GetSummaryPage(fs(), segno);
  Summary &summary = summary_page->GetAddress<SummaryBlock>()
                         ->entries[file_node.blk_addr - segment_manager.StartBlock(segno)];
  const Summary valid_summary = summary;

  // GC does not move a node when a summary entry has its nid, but the block of the entry is not
  // that of the node.
  summary.nid = CpuToLe(safemath::checked_cast<nid_t>(root()->Ino()));
  EXPECT_EQ(GcTester::DoGarbageCollect(segment_manager, segno, GcType::kFgGc), ZX_OK);
  summary = valid_summary;

  NodeInfo file_node_after_gc, root_node_after_gc;
  ASSERT_EQ(node_manager.GetNodeInfo(file->Ino(), file_node_after_gc), ZX_OK);
  ASSERT_EQ(node_manager.GetNodeInfo(root()->Ino(), root_node_after_gc), ZX_OK);
  ASSERT_EQ(file_node_after_gc.blk_addr, file_node.blk_addr);
  ASSERT_EQ(root_node_after_gc.blk_addr, root_node.blk_addr);

  // GC moves the inode block with the valid summary entry.
  ASSERT_EQ(GcTester::DoGarbageCollect(segment_manager, segno, GcType::kFgGc), ZX_OK);
  ASSERT_EQ(node_manager.GetNodeInfo(file->Ino(), file_node_after_gc), ZX_OK);
  ASSERT_NE(file_node_after_gc.blk_addr, file_node.blk_addr);
}

TEST_F(GcTest, ReadVmoDuringGc) {
  DirtySeglistInfo *dirty_info = &fs().GetSegmentManager().GetDirtySegmentInfo();
  FreeSegmapInfo *free_info = &fs().GetSegmentManager().GetFreeSegmentInfo();

  TestFile file = root().CreateFile("test");
  ASSERT_TRUE(file);

  uint8_t buffer[kBlockSize] = {
      0xAA,
  };
  file.Append(buffer, kBlockSize);
  file->Writeback(true, true);

  fs().GetSegmentManager().AllocateNewSegments();
  fs().SyncFs();

  zx::result addrs_or = file->FindAddresses(0, 1);
  ASSERT_TRUE(addrs_or.is_ok());

  // gc target segno
  auto target_segno = fs().GetSegmentManager().GetSegmentNumber(addrs_or->front());

  // Check victim seg is dirty
  ASSERT_TRUE(dirty_info->dirty_segmap[static_cast<int>(DirtyType::kDirty)].GetOne(target_segno));
  ASSERT_TRUE(free_info->free_segmap.GetOne(target_segno));

  // Evict |file| to delete paged_vmo
  fbl::RefPtr<File> closed_file(file.get());
  file.Close();
  ASSERT_EQ(fs().GetVCache().Evict(closed_file.get()), ZX_OK);
  closed_file.reset();

  // Do gc
  ASSERT_EQ(GcTester::DoGarbageCollect(fs().GetSegmentManager(), target_segno, GcType::kFgGc),
            ZX_OK);

  // Check victim seg is clean
  ASSERT_FALSE(dirty_info->dirty_segmap[static_cast<int>(DirtyType::kDirty)].GetOne(target_segno));

  file = root().OpenFile("test");
  ASSERT_TRUE(file);
  // Check data after gc
  uint8_t read[kBlockSize] = {
      0,
  };
  file.ReadAt(read, sizeof(read), 0);
  ASSERT_EQ(std::memcmp(buffer, read, sizeof(read)), 0);

  file.Close();
}

class GcTestWithLargeSec : public F2fsTest,
                           public testing::WithParamInterface<std::pair<uint64_t, uint32_t>> {
 protected:
  GcTestWithLargeSec()
      : F2fsTest(TestEnvOptions{.block_count = GetParam().first,
                                .mkfs_options = MkfsOptions{.segs_per_sec = GetParam().second}}
                     .SetMountOption(MountOption::kForceLfs, 1)) {}
};

TEST_P(GcTestWithLargeSec, SegmentDirtyInfo) TA_NO_THREAD_SAFETY_ANALYSIS {
  constexpr uint32_t kInvalidRatio = 25;
  auto files = MakeGcTriggerCondition(env_, kInvalidRatio);
  DirtySeglistInfo *dirty_info = &fs().GetSegmentManager().GetDirtySegmentInfo();

  // Get Victim
  uint32_t last_victim =
      fs().GetSegmentManager().GetLastVictim(static_cast<int>(GcMode::kGcGreedy));
  auto victim_seg_or = fs().GetSegmentManager().GetVictimByDefault(
      GcType::kFgGc, CursegType::kNoCheckType, AllocType::kLFS);
  ASSERT_FALSE(victim_seg_or.is_error());
  uint32_t victim_seg = victim_seg_or.value();
  fs().GetSegmentManager().SetLastVictim(static_cast<int>(GcMode::kGcGreedy), last_victim);
  fs().GetSegmentManager().SetCurVictimSec(kNullSecNo);

  // Check at least one of victim seg is dirty
  bool is_dirty = false;
  const uint32_t start_segno = victim_seg - (victim_seg % fs().GetSuperblockInfo().GetSegsPerSec());
  for (uint32_t i = 0; i < fs().GetSuperblockInfo().GetSegsPerSec(); ++i) {
    is_dirty |=
        dirty_info->dirty_segmap[static_cast<int>(DirtyType::kDirty)].GetOne(start_segno + i);
  }
  ASSERT_TRUE(is_dirty);

  // Copy prev nr_dirty info
  int prev_nr_dirty[static_cast<int>(DirtyType::kNrDirtytype)] = {};
  memcpy(prev_nr_dirty, dirty_info->nr_dirty, sizeof(prev_nr_dirty));

  // Trigger GC
  size_t to_secure = files.size() * kFileBlocks * kInvalidRatio / 100;
  auto result = StartGc(fs(), safemath::checked_cast<uint32_t>(to_secure));
  ASSERT_FALSE(result.is_error()) << result.status_string();

  // Check victim seg is clean
  for (uint32_t i = 0; i < fs().GetSuperblockInfo().GetSegsPerSec(); ++i) {
    ASSERT_FALSE(
        dirty_info->dirty_segmap[static_cast<int>(DirtyType::kDirty)].GetOne(start_segno + i));
  }

  // Check nr_dirty decreased
  for (int i = static_cast<int>(DirtyType::kDirtyHotData); i <= static_cast<int>(DirtyType::kDirty);
       ++i) {
    ASSERT_TRUE(dirty_info->nr_dirty[i] <= prev_nr_dirty[i]);
  }
}

TEST_P(GcTestWithLargeSec, SegmentFreeInfo) TA_NO_THREAD_SAFETY_ANALYSIS {
  constexpr uint32_t kInvalidRatio = 25;
  auto files = MakeGcTriggerCondition(env_, kInvalidRatio);
  FreeSegmapInfo *free_info = &fs().GetSegmentManager().GetFreeSegmentInfo();

  // Get Victim
  uint32_t last_victim =
      fs().GetSegmentManager().GetLastVictim(static_cast<int>(GcMode::kGcGreedy));
  auto victim_seg_or = fs().GetSegmentManager().GetVictimByDefault(
      GcType::kFgGc, CursegType::kNoCheckType, AllocType::kLFS);
  ASSERT_FALSE(victim_seg_or.is_error());
  uint32_t victim_seg = victim_seg_or.value();
  fs().GetSegmentManager().SetLastVictim(static_cast<int>(GcMode::kGcGreedy), last_victim);
  fs().GetSegmentManager().SetCurVictimSec(kNullSecNo);
  uint32_t victim_sec = fs().GetSegmentManager().GetSecNo(victim_seg);

  // Check victim sec is not free
  ASSERT_TRUE(free_info->free_secmap.GetOne(victim_sec));

  // Trigger GC
  size_t to_secure = kFileBlocks;
  auto result = StartGc(fs(), safemath::checked_cast<uint32_t>(to_secure));
  ASSERT_FALSE(result.is_error()) << result.status_string();

  fs().SyncFs();
  // Check victim sec is freed
  ASSERT_FALSE(free_info->free_secmap.GetOne(victim_sec));
}

TEST_P(GcTestWithLargeSec, SecureSpaceFromDataSegments) {
  constexpr uint32_t kInvalidRatio = 25;
  auto files = MakeGcTriggerCondition(env_, kInvalidRatio);
  size_t to_secure = std::min(safemath::checked_cast<size_t>(kFileBlocks),
                              files.size() * kFileBlocks * kInvalidRatio / 100);
  // It should be able to create new files on free blocks that gc acquires.
  for (uint32_t i = 0; i < to_secure; ++i) {
    std::string file_name = "_" + std::to_string(i);
    zx::result test_file = root()->Create(file_name, fs::CreationType::kFile);
    ASSERT_TRUE(test_file.is_ok()) << test_file.status_string();
    test_file->Close();
  }
}

TEST_P(GcTestWithLargeSec, SecureSpaceFromNodeSegments) {
  size_t num_files = 0;
  std::vector<fbl::RefPtr<VnodeF2fs>> deleted;
  while (true) {
    std::string file_name = "_" + std::to_string(num_files);
    zx::result test_file = root()->Create(file_name, fs::CreationType::kFile);
    if (test_file.is_error()) {
      break;
    }
    test_file->Close();
    if (num_files++ % 2) {
      deleted.push_back(fbl::RefPtr<VnodeF2fs>::Downcast(*std::move(test_file)));
    }
  }
  fs().SyncFs();

  DirtySeglistInfo &dirty_info = fs().GetSegmentManager().GetDirtySegmentInfo();
  ASSERT_EQ(dirty_info.nr_dirty[static_cast<int>(DirtyType::kDirtyWarmNode)], 0);
  // Make dirty node segments
  for (const auto &vnode : deleted) {
    root().DeleteFile(vnode->GetNameView());
  }
  deleted.clear();
  fs().SyncFs();
  ASSERT_EQ(dirty_info.nr_dirty[static_cast<int>(DirtyType::kDirtyWarmNode)],
            safemath::checked_cast<int>(num_files / kDefaultBlocksPerSegment));

  // It should be able to create new files on free segments that gc acquires from dirty segments.
  for (uint32_t i = 0; i < num_files; ++i) {
    if (i % 2) {
      std::string file_name = "_" + std::to_string(i);
      zx::result test_file = root()->Create(file_name, fs::CreationType::kFile);
      ASSERT_TRUE(test_file.is_ok()) << test_file.status_string();
      test_file->Close();
    }
  }
}

TEST_P(GcTestWithLargeSec, GcConsistency) {
  constexpr uint32_t kInvalidRatio = 25;
  auto files = MakeGcTriggerCondition(env_, kInvalidRatio);

  // It secures enough free sections.
  size_t to_secure = files.size() * kFileBlocks * kInvalidRatio / 100;
  auto secs_or = StartGc(fs(), safemath::checked_cast<uint32_t>(to_secure));
  ASSERT_TRUE(secs_or.is_ok());

  for (auto &file : files) {
    TestFile opened = root().OpenFile(file->GetNameView());
    ASSERT_EQ(opened.get(), file.get());
    char buf[kBlockSize] = {
        0,
    };
    opened.ReadAt(buf, sizeof(buf), 0);
    f2fs_hash_t hash = DentryHash(file->GetNameView());
    ASSERT_EQ(std::memcmp(buf, &hash, sizeof(hash)), 0);
  }
}

const std::array<std::pair<uint64_t, uint32_t>, 2> kSecParams = {
    {{kDefaultSectorCount, 1}, {2 * kDefaultSectorCount, 2}}};
INSTANTIATE_TEST_SUITE_P(GcTestWithLargeSec, GcTestWithLargeSec, ::testing::ValuesIn(kSecParams));

class GcTestWithSsrAndLfs : public F2fsTest, public testing::WithParamInterface<bool> {
 protected:
  GcTestWithSsrAndLfs()
      : F2fsTest(TestEnvOptions{}.SetMountOption(MountOption::kForceLfs, GetParam())) {}
};

TEST_P(GcTestWithSsrAndLfs, TruncateAndLargeFsync) {
  TestFile test_file = root().CreateFile("test");
  ASSERT_TRUE(test_file);
  std::array<uint8_t, kBlockSize> buf;
  size_t num_blocks = 0;
  size_t out;
  // Append |test_file| until the out of space
  while (true) {
    zx_status_t ret = test_file.Write(buf.data(), sizeof(buf), num_blocks * sizeof(buf), &out);
    if (ret == ZX_OK) {
      LockedPage page;
      zx_status_t ret = test_file->GrabLockedPage(num_blocks, &page);
      ASSERT_EQ(ret, ZX_OK);
      ASSERT_TRUE(page->IsDirty());
      ++num_blocks;
      continue;
    }
    ASSERT_EQ(ret, ZX_ERR_NO_SPACE);
    break;
  }
  ASSERT_EQ(test_file->GetSize(), num_blocks * sizeof(buf));
  test_file->SyncFile();
  // 4KiB Rand W. & fsync() for 10 * the size of |test_file|
  for (uint32_t j = 1; j <= 10; ++j) {
    for (size_t i = 0; i < num_blocks; ++i) {
      zx_status_t ret = test_file.Write(buf.data(), sizeof(buf), i * sizeof(buf), &out);
      ASSERT_EQ(ret, ZX_OK);
    }
    test_file->Truncate((num_blocks - j) * kBlockSize);
    test_file->SyncFile();
  }

  test_file.Close();
}

TEST_P(GcTestWithSsrAndLfs, FillAndRemount) {
  zx::result test_dir = root()->Create("test", fs::CreationType::kDirectory);
  ASSERT_TRUE(test_dir.is_ok()) << test_dir.status_string();
  size_t file_no = 0;
  const std::string prefix(kMaxNameLen - 10, '.');
  while (true) {
    zx::result child_or =
        test_dir->Create(std::string(prefix + std::to_string(file_no++)), fs::CreationType::kFile);
    if (child_or.is_error()) {
      break;
    }
    child_or->Close();
  }
  FX_LOGS(WARNING) << " created : " << file_no;
  test_dir->Close();
  *test_dir = nullptr;
  // No victim is available since there is no dirty segment.
  zx::result victim_or =
      fs().GetSegmentManager().GetGcVictim(GcType::kFgGc, CursegType::kNoCheckType);
  ASSERT_TRUE(victim_or.is_error());
  env_.Remount();

  // Checkpoint writes during remount yield dirty segments.
  victim_or = fs().GetSegmentManager().GetGcVictim(GcType::kFgGc, CursegType::kNoCheckType);
  ASSERT_TRUE(victim_or.is_ok());
  size_t before = *victim_or;
  env_.Remount();

  // GC should not happen.
  victim_or = fs().GetSegmentManager().GetGcVictim(GcType::kFgGc, CursegType::kNoCheckType);
  ASSERT_TRUE(victim_or.is_ok());
  ASSERT_EQ(before, *victim_or);
  before = *victim_or;
  // Punch holes on node segments.
  size_t num_holes = 0;
  {
    TestDir dir = root().OpenDir("test");
    ASSERT_TRUE(dir);
    for (size_t i = 1;; i += 2) {
      if (dir->Unlink(std::string(prefix + std::to_string(i)), false) != ZX_OK) {
        break;
      }
      num_holes++;
    }
    dir.Close();
    FX_LOGS(WARNING) << " deleted : " << num_holes;
  }
  env_.Remount();

  // GC should not happen.
  victim_or = fs().GetSegmentManager().GetGcVictim(GcType::kFgGc, CursegType::kNoCheckType);
  ASSERT_TRUE(victim_or.is_ok());
  ASSERT_EQ(before, *victim_or);

  // Fill holes with data
  constexpr char buf[kBlockSize] = {
      0,
  };
  TestDir dir = root().OpenDir("test");
  ASSERT_TRUE(dir);
  TestFile file = dir.OpenFile(std::string(prefix + "0"));
  ASSERT_TRUE(file);
  size_t num_blocks = 0;
  while (true) {
    size_t out;
    zx_status_t ret = file.Write(buf, sizeof(buf), num_blocks++ * sizeof(buf), &out);
    if (ret != ZX_OK || num_blocks >= num_holes / 2) {
      break;
    }
  }
  file.Close();
  FX_LOGS(WARNING) << " written data blocks : " << num_blocks;

  // Fill holes with vnodes
  num_blocks = 0;
  while (true) {
    zx::result child_or =
        dir->Create(std::string(prefix + std::to_string(++file_no)), fs::CreationType::kFile);
    if (child_or.is_error()) {
      break;
    }
    child_or->Close();
    num_blocks++;
  }
  FX_LOGS(WARNING) << " created vnodes : " << num_blocks;
  dir.Close();
  env_.Remount();

  // GC ran already.
  victim_or = fs().GetSegmentManager().GetGcVictim(GcType::kFgGc, CursegType::kNoCheckType);
  ASSERT_TRUE(victim_or.is_ok());
  if (fs().GetSuperblockInfo().TestOpt(MountOption::kForceLfs)) {
    ASSERT_NE(before, *victim_or);
  } else {
    ASSERT_EQ(before, *victim_or);
  }
}

const std::array<bool, 2> kAllocParams = {false, true};
INSTANTIATE_TEST_SUITE_P(GcTestWithSsrAndLfs, GcTestWithSsrAndLfs,
                         ::testing::ValuesIn(kAllocParams));

}  // namespace
}  // namespace f2fs
