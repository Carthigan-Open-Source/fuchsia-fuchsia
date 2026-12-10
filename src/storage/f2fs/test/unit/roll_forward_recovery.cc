// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <array>
#include <cstdint>
#include <string>
#include <string_view>
#include <vector>

#include <safemath/checked_math.h>

#include "src/storage/f2fs/f2fs.h"
#include "src/storage/f2fs/test/unit/test_env.h"
#include "unit_lib.h"

namespace f2fs {
namespace {

zx_status_t CheckDataPage(F2fs &fs, pgoff_t data_blkaddr, uint32_t index) {
  zx_status_t ret = ZX_ERR_INVALID_ARGS;
  LockedPage page;
  if (ret = fs.GetMetaPage(data_blkaddr, &page); ret != ZX_OK) {
    return ret;
  }
  if (*static_cast<uint32_t *>(page->GetAddress()) == index) {
    ret = ZX_OK;
  }
  return ret;
}

block_t StartBidxOfNodeWithoutVnode(NodePage &node_page) {
  constexpr uint32_t kOfsInode = 0;
  constexpr uint32_t kOfsDirectNode2 = 2;
  constexpr uint32_t kOfsIndirectNode1 = 3;
  constexpr uint32_t kOfsIndirectNode2 = 4 + kNidsPerBlock;
  constexpr uint32_t kOfsDoubleIndirectNode = 5 + 2 * kNidsPerBlock;
  size_t node_ofs = node_page.OfsOfNode();
  size_t num_of_indirect_nodes = 0;

  if (node_ofs == kOfsInode) {
    return 0;
  }
  if (node_ofs <= kOfsDirectNode2) {
    num_of_indirect_nodes = 0;
  } else if (node_ofs >= kOfsIndirectNode1 && node_ofs < kOfsIndirectNode2) {
    num_of_indirect_nodes = 1;
  } else if (node_ofs >= kOfsIndirectNode2 && node_ofs < kOfsDoubleIndirectNode) {
    num_of_indirect_nodes = 2;
  } else if (node_ofs == kOfsDoubleIndirectNode || node_ofs == kOfsDoubleIndirectNode + 1) {
    num_of_indirect_nodes = 3;
  } else {
    num_of_indirect_nodes = (node_ofs - kOfsDoubleIndirectNode - 2) / (kNidsPerBlock + 1) + 4;
  }

  size_t bidx = node_ofs - num_of_indirect_nodes - 1;
  // Since the test does not use InlineXattr, Use |kAddrsPerInode| value instead of
  // |VnodeF2fs::GetAddrsPerInode| function.
  return safemath::checked_cast<block_t>(
      (kAddrsPerInode + safemath::CheckMul(bidx, kAddrsPerBlock)).ValueOrDie());
}

zx::result<pgoff_t> CheckNodePage(F2fs &fs, NodePage &node_page) {
  uint32_t block_count = 0, start_index = 0, checked = 0;

  if (node_page.IsInode()) {
    block_count = kAddrsPerInode;
  } else {
    block_count = kAddrsPerBlock;
  }

  start_index = StartBidxOfNodeWithoutVnode(node_page);

  for (uint32_t index = 0; index < block_count; ++index) {
    block_t data_blkaddr = node_page.GetBlockAddr(index);
    if (data_blkaddr == kNullAddr) {
      continue;
    }
    if (CheckDataPage(fs, data_blkaddr, safemath::checked_cast<uint32_t>(start_index + index)) !=
        ZX_OK) {
      return zx::error(ZX_ERR_INVALID_ARGS);
    }
    ++checked;
  }
  return zx::ok(checked);
}

using BlockData = std::array<uint32_t, kBlockSize / sizeof(uint32_t)>;

// Options to mount f2fs with roll-forward recovery.
TestEnvOptions RollForwardOptions(uint64_t block_count = kDefaultSectorCount) {
  TestEnvOptions options;
  options.block_count = block_count;
  EXPECT_EQ(options.mount_options.SetValue(MountOption::kDisableRollForward, 0), ZX_OK);
  return options;
}

uint64_t CheckpointVer(F2fs &fs) { return fs.GetSuperblockInfo().GetCheckpoint().checkpoint_ver; }

// It fsyncs |vnode|, and returns the number of checkpoints that fsync wrote.
uint64_t CheckpointsByFsync(F2fs &fs, VnodeF2fs &vnode) {
  const uint64_t checkpoint_ver = CheckpointVer(fs);
  EXPECT_EQ(vnode.SyncFile(false), ZX_OK);
  return CheckpointVer(fs) - checkpoint_ver;
}

// It appends |block_count| blocks to |file|. It fills the block at |index| with
// |index| + |signature|.
void AppendBlocks(File &file, pgoff_t block_count, uint32_t signature = 0) {
  for (uint32_t index = 0; index < block_count; ++index) {
    BlockData block;
    block.fill(index + signature);
    FileTester::AppendToFile(&file, block.data(), kBlockSize);
  }
}

// It checks that |file| has the blocks that AppendBlocks() wrote.
void CheckBlocks(File &file, pgoff_t block_count, uint32_t signature = 0) {
  ASSERT_EQ(file.GetSize(), block_count * kBlockSize);
  for (uint32_t index = 0; index < block_count; ++index) {
    BlockData block;
    FileTester::ReadFromFile(&file, block.data(), kBlockSize,
                             static_cast<size_t>(index) * kBlockSize);
    ASSERT_EQ(block[0], index + signature);
  }
}

void Rename(Dir &old_dir, std::string_view old_name, Dir &new_dir, std::string_view new_name) {
  ASSERT_EQ(old_dir.Rename(fbl::RefPtr<Dir>(&new_dir), old_name, new_name, false, false), ZX_OK);
}

void CheckFsyncedFile(F2fs &fs, ino_t ino, pgoff_t data_page_count, pgoff_t node_page_count) {
  block_t data_blkaddr = fs.GetSegmentManager().NextFreeBlkAddr(CursegType::kCursegWarmNode);
  uint64_t curr_checkpoint_ver = fs.GetSuperblockInfo().GetCheckpointVer(true);
  pgoff_t checked_data_page_count = 0;
  pgoff_t checked_node_page_count = 0;

  while (true) {
    LockedPage page;
    ASSERT_EQ(fs.GetMetaPage(data_blkaddr, &page), ZX_OK);
    NodePage *node_page = &page.GetPage<NodePage>();

    if (curr_checkpoint_ver != node_page->CpverOfNode()) {
      break;
    }

    if (node_page->InoOfNode() == ino) {
      if (node_page_count == ++checked_node_page_count) {
        ASSERT_TRUE(node_page->IsFsyncDnode());
      } else {
        ASSERT_FALSE(node_page->IsFsyncDnode());
      }
      auto result = CheckNodePage(fs, *node_page);
      ASSERT_EQ(result.status_value(), ZX_OK);
      checked_data_page_count += result.value();
    }
    data_blkaddr = node_page->NextBlkaddrOfNode();
  }
  ASSERT_EQ(checked_data_page_count, data_page_count);
  ASSERT_EQ(checked_node_page_count, node_page_count);
}

struct FsyncedFile {
  const char *name;
  pgoff_t data_page_count;
  pgoff_t node_page_count;
};

class FsyncBlocksTest : public testing::TestWithParam<FsyncedFile> {};

TEST_P(FsyncBlocksTest, WritesBlocksWithoutCheckpoint) {
  F2fsTestEnv env(RollForwardOptions(kSectorCount100MiB));

  // 1. Create file and write data pages
  OpenVnode<File> file = env.CreateFile(env.root(), "fsync_file");
  ASSERT_TRUE(file);
  AppendBlocks(*file, GetParam().data_page_count);

  // 2. Fsync file
  const ino_t ino = file->Ino();
  const block_t next_node_blkaddr =
      env.fs().GetSegmentManager().NextFreeBlkAddr(CursegType::kCursegWarmNode);
  const block_t next_data_blkaddr =
      env.fs().GetSegmentManager().NextFreeBlkAddr(CursegType::kCursegWarmData);
  const uint64_t checkpoint_ver = CheckpointVer(env.fs());
  // Checkpoint should not be performed instead of fsync
  ASSERT_EQ(CheckpointsByFsync(env.fs(), *file), 0U);
  file.Close();

  // 3. SPO
  env.PowerCut();

  // 4. Remount without roll-forward recovery
  ASSERT_EQ(env.mount_options().SetValue(MountOption::kDisableRollForward, 1), ZX_OK);
  env.Mount();
  ASSERT_EQ(CheckpointVer(env.fs()), checkpoint_ver);

  // 5. Check fsynced inode pages
  ASSERT_EQ(env.fs().GetSegmentManager().NextFreeBlkAddr(CursegType::kCursegWarmNode),
            next_node_blkaddr);
  ASSERT_EQ(env.fs().GetSegmentManager().NextFreeBlkAddr(CursegType::kCursegWarmData),
            next_data_blkaddr);
  CheckFsyncedFile(env.fs(), ino, GetParam().data_page_count, GetParam().node_page_count);
}

INSTANTIATE_TEST_SUITE_P(
    FsyncRecoveryTest, FsyncBlocksTest,
    testing::Values(FsyncedFile{"Inode", 1, 1}, FsyncedFile{"Dnode", kAddrsPerInode + 1, 2},
                    FsyncedFile{"IndirectDnode", kAddrsPerInode + kAddrsPerBlock * 2 + 1, 4}),
    [](const testing::TestParamInfo<FsyncedFile> &info) { return std::string(info.param.name); });

TEST(FsyncRecoveryTest, FsyncCheckpoint) {
  F2fsTestEnv env(RollForwardOptions());

  // 1. Fsync directory
  OpenVnode<Dir> dir = env.CreateDir(env.root(), "fsync_dir");
  ASSERT_TRUE(dir);
  // fsync should trigger checkpoint
  ASSERT_EQ(CheckpointsByFsync(env.fs(), *dir), 1U);
  dir.Close();

  // 2. Fsync Nlink > 1
  OpenVnode<File> file = env.CreateFile(env.root(), "fsync_file_nlink");
  ASSERT_TRUE(file);
  file->IncrementLink();
  // fsync should trigger checkpoint
  ASSERT_EQ(CheckpointsByFsync(env.fs(), *file), 1U);
  file->DecrementLink();
  file->SetDirty();
  file.Close();

  // 3. Fsync vnode with kNeedCp flag
  file = env.CreateFile(env.root(), "fsync_file_need_cp");
  ASSERT_TRUE(file);
  file->SetFlag(InodeInfoFlag::kNeedCp);
  // fsync should trigger checkpoint
  ASSERT_EQ(CheckpointsByFsync(env.fs(), *file), 1U);
  file.Close();

  // 4. Not enough SpaceForRollForward
  file = env.CreateFile(env.root(), "fsync_file_space_for_roll_forward");
  ASSERT_TRUE(file);
  block_t temp_user_block_count = env.fs().GetSuperblockInfo().GetTotalBlockCount();
  env.fs().GetSuperblockInfo().SetTotalBlockCount(0);
  // fsync should trigger checkpoint
  ASSERT_EQ(CheckpointsByFsync(env.fs(), *file), 1U);
  env.fs().GetSuperblockInfo().SetTotalBlockCount(temp_user_block_count);
  file.Close();

  // 5. NeedToSyncDir()
  dir = env.CreateDir(env.root(), "parent_dir");
  ASSERT_TRUE(dir);
  file = env.CreateFile(*dir, "fsync_file");
  ASSERT_TRUE(file);
  // fsync should trigger checkpoint
  ASSERT_EQ(CheckpointsByFsync(env.fs(), *file), 1U);
  file.Close();
  dir.Close();

  // 6. Enable kMountDisableRollForward option
  // Remount without roll-forward recovery
  env.Unmount();
  ASSERT_EQ(env.mount_options().SetValue(MountOption::kDisableRollForward, 1), ZX_OK);
  env.Mount();

  file = env.CreateFile(env.root(), "fsync_file_disable_roll_forward");
  ASSERT_TRUE(file);
  // fsync should trigger checkpoint
  ASSERT_EQ(CheckpointsByFsync(env.fs(), *file), 1U);
}

TEST(FsyncRecoveryTest, FsyncRecoveryIndirectDnode) {
  F2fsTestEnv env(RollForwardOptions(kSectorCount100MiB));

  // 1. Create file and write data pages to use indirect dnode.
  const pgoff_t data_page_count = kAddrsPerInode + kAddrsPerBlock * 2 + 1;
  constexpr std::string_view kFileName = "recovery_indirect_dnode_file";
  OpenVnode<File> file = env.CreateFile(env.root(), kFileName);
  ASSERT_TRUE(file);
  AppendBlocks(*file, data_page_count);

  // 2. Fsync file
  const uint64_t checkpoint_ver = CheckpointVer(env.fs());
  // Checkpoint should not be performed instead of fsync
  ASSERT_EQ(CheckpointsByFsync(env.fs(), *file), 0U);
  file.Close();

  // 3. SPO
  env.PowerCut();

  // 4. Remount with roll-forward recovery
  env.Mount();
  ASSERT_EQ(CheckpointVer(env.fs()), checkpoint_ver + 1);

  // 5. Check fsynced file
  file = env.OpenFile(env.root(), kFileName);
  ASSERT_TRUE(file);
  CheckBlocks(*file, data_page_count);
}

TEST(FsyncRecoveryTest, FsyncRecoveryMultipleFiles) {
  F2fsTestEnv env(RollForwardOptions(kSectorCount100MiB));

  const pgoff_t data_page_count = kAddrsPerInode + kAddrsPerBlock * 2 + 1;
  constexpr std::string_view kFileName1 = "recovery_file_1";
  constexpr std::string_view kFileName2 = "recovery_file_2";
  constexpr uint32_t kSignature1 = 0x111111;
  constexpr uint32_t kSignature2 = 0x222222;

  // 1. Create file 1
  OpenVnode<File> file_1 = env.CreateFile(env.root(), kFileName1);
  ASSERT_TRUE(file_1);
  AppendBlocks(*file_1, data_page_count, kSignature1);

  // 2. Fsync file 1
  const uint64_t checkpoint_ver = CheckpointVer(env.fs());
  // Checkpoint should not be performed instead of fsync
  ASSERT_EQ(CheckpointsByFsync(env.fs(), *file_1), 0U);

  // 3. Create file 2
  OpenVnode<File> file_2 = env.CreateFile(env.root(), kFileName2);
  ASSERT_TRUE(file_2);
  AppendBlocks(*file_2, data_page_count, kSignature2);

  // 4. Fsync file 2
  // Checkpoint should not be performed instead of fsync
  ASSERT_EQ(CheckpointsByFsync(env.fs(), *file_2), 0U);
  file_1.Close();
  file_2.Close();

  // 5. SPO
  env.PowerCut();

  // 6. Remount with roll-forward recovery
  env.Mount();
  ASSERT_EQ(CheckpointVer(env.fs()), checkpoint_ver + 1);

  // 7. Check fsynced file 1
  file_1 = env.OpenFile(env.root(), kFileName1);
  ASSERT_TRUE(file_1);
  CheckBlocks(*file_1, data_page_count, kSignature1);

  // 8. Check fsynced file 2
  file_2 = env.OpenFile(env.root(), kFileName2);
  ASSERT_TRUE(file_2);
  CheckBlocks(*file_2, data_page_count, kSignature2);
}

TEST(FsyncRecoveryTest, FsyncRecoveryInlineData) {
  srand(testing::UnitTest::GetInstance()->random_seed());

  F2fsTestEnv env(RollForwardOptions());

  // The inline_data recovery policy is as follows.
  // [prev.] [next] of inline_data flag
  //    o       o  -> 1. recover inline_data
  //    o       x  -> 2. remove inline_data, and then recover data blocks

  // 1. recover inline_data
  // Inline file creation
  constexpr std::string_view kFileName = "inline";
  OpenVnode<File> file = env.CreateFile(env.root(), kFileName);
  ASSERT_TRUE(file);
  file->SetFlag(InodeInfoFlag::kInlineData);
  FileTester::CheckInlineFile(file.get());

  env.fs().SyncFs();

  // Write until entire inline data space is written
  size_t target_size = file->MaxInlineData() - 1;
  auto w_buf = std::make_unique<char[]>(file->MaxInlineData());
  auto r_buf = std::make_unique<char[]>(file->MaxInlineData());

  for (size_t i = 0; i < file->MaxInlineData(); ++i) {
    w_buf[i] = static_cast<char>(rand());
  }

  // fill inline data
  FileTester::AppendToInline(file.get(), w_buf.get(), target_size);
  FileTester::CheckInlineFile(file.get());
  ASSERT_EQ(file->GetSize(), target_size);

  // fsync()
  ASSERT_EQ(file->SyncFile(false), ZX_OK);
  file.Close();

  // SPO and remount with roll-forward recovery
  // |file| should be recovered with the inline data.
  env.PowerCut();
  env.Mount();

  file = env.OpenFile(env.root(), kFileName);
  ASSERT_TRUE(file);
  FileTester::CheckInlineFile(file.get());

  file->ConvertInlineData();
  FileTester::CheckNonInlineFile(file.get());

  // fsync()
  ASSERT_EQ(file->GetSize(), target_size);
  ASSERT_EQ(file->SyncFile(false), ZX_OK);
  file.Close();

  // SPO and remount with roll-forward recovery
  // |file| should be recovered without any inline data.
  env.PowerCut();
  env.Mount();

  file = env.OpenFile(env.root(), kFileName);
  ASSERT_TRUE(file);
  FileTester::CheckNonInlineFile(file.get());

  ASSERT_EQ(file->GetSize(), target_size);
  FileTester::ReadFromFile(file.get(), r_buf.get(), target_size, 0);
  ASSERT_EQ(memcmp(r_buf.get(), w_buf.get(), target_size), 0);
}

TEST(FsyncRecoveryTest, RecoveryWithoutFsync) {
  F2fsTestEnv env(RollForwardOptions());

  // 1. Create file and write a data page.
  constexpr std::string_view kFileName = "recovery_without_fsync_file";
  OpenVnode<File> file = env.CreateFile(env.root(), kFileName);
  ASSERT_TRUE(file);
  AppendBlocks(*file, 1);
  file.Close();

  // 2. SPO without fsync
  env.PowerCut();

  // 3. Remount with roll-forward recovery
  env.Mount();

  // 4. File not found.
  fbl::RefPtr<fs::Vnode> vnode;
  ASSERT_EQ(env.root().Lookup(kFileName, &vnode), ZX_ERR_NOT_FOUND);
}

TEST(FsyncRecoveryTest, RenameFileWithStrictFsync) {
  F2fsTestEnv env(RollForwardOptions());

  // This is same scenario of xfstest generic/342
  constexpr uint32_t kFirstSignature = 0xa1;
  constexpr uint32_t kSecondSignature = 0xb2;
  constexpr pgoff_t kDataPageCount = 4;

  // 1. Create "a"
  OpenVnode<Dir> dir = env.CreateDir(env.root(), "a");
  ASSERT_TRUE(dir);
  ASSERT_EQ(dir->SyncFile(false), ZX_OK);

  // 2. Create "a/foo"
  OpenVnode<File> first_foo = env.CreateFile(*dir, "foo");
  ASSERT_TRUE(first_foo);
  AppendBlocks(*first_foo, kDataPageCount, kFirstSignature);
  ASSERT_EQ(first_foo->SyncFile(false), ZX_OK);

  // 3. Rename "a/foo" to "a/bar"
  Rename(*dir, "foo", *dir, "bar");

  // 4. Create "a/foo"
  OpenVnode<File> second_foo = env.CreateFile(*dir, "foo");
  ASSERT_TRUE(second_foo);
  AppendBlocks(*second_foo, kDataPageCount, kSecondSignature);

  // 5. Fsync "a/foo"
  // Checkpoint should be performed instead of fsync in STRICT mode
  ASSERT_EQ(CheckpointsByFsync(env.fs(), *second_foo), 1U);
  first_foo.Close();
  second_foo.Close();
  dir.Close();

  // 6. SPO
  env.PowerCut();

  // 7. Remount
  env.Mount();
  dir = env.OpenDir(env.root(), "a");
  ASSERT_TRUE(dir);

  // 8. Check "a/bar"
  first_foo = env.OpenFile(*dir, "bar");
  ASSERT_TRUE(first_foo);
  CheckBlocks(*first_foo, kDataPageCount, kFirstSignature);

  // 9. Check "a/foo"
  second_foo = env.OpenFile(*dir, "foo");
  ASSERT_TRUE(second_foo);
  CheckBlocks(*second_foo, kDataPageCount, kSecondSignature);
}

TEST(FsyncRecoveryTest, RenameFileToOtherDirWithStrictFsync) {
  F2fsTestEnv env(RollForwardOptions());

  constexpr uint32_t kFirstSignature = 0xa1;
  constexpr uint32_t kSecondSignature = 0xb2;
  constexpr pgoff_t kDataPageCount = 4;

  // 1. Create "a" and "b"
  OpenVnode<Dir> dir_a = env.CreateDir(env.root(), "a");
  ASSERT_TRUE(dir_a);
  ASSERT_EQ(dir_a->SyncFile(false), ZX_OK);

  OpenVnode<Dir> dir_b = env.CreateDir(env.root(), "b");
  ASSERT_TRUE(dir_b);
  ASSERT_EQ(dir_b->SyncFile(false), ZX_OK);

  // 2. Create "a/foo"
  OpenVnode<File> first_foo = env.CreateFile(*dir_a, "foo");
  ASSERT_TRUE(first_foo);
  AppendBlocks(*first_foo, kDataPageCount, kFirstSignature);
  ASSERT_EQ(first_foo->SyncFile(false), ZX_OK);

  // 3. Rename "a/foo" to "b/bar"
  Rename(*dir_a, "foo", *dir_b, "bar");

  // 4. Create "a/foo"
  OpenVnode<File> second_foo = env.CreateFile(*dir_a, "foo");
  ASSERT_TRUE(second_foo);
  AppendBlocks(*second_foo, kDataPageCount, kSecondSignature);

  // 5. Fsync "a/foo"
  // Checkpoint should be performed instead of fsync in STRICT mode
  ASSERT_EQ(CheckpointsByFsync(env.fs(), *second_foo), 1U);
  first_foo.Close();
  second_foo.Close();
  dir_a.Close();
  dir_b.Close();

  // 6. SPO
  env.PowerCut();

  // 7. Remount
  env.Mount();
  dir_a = env.OpenDir(env.root(), "a");
  ASSERT_TRUE(dir_a);
  dir_b = env.OpenDir(env.root(), "b");
  ASSERT_TRUE(dir_b);

  // 8. Check "b/bar"
  first_foo = env.OpenFile(*dir_b, "bar");
  ASSERT_TRUE(first_foo);
  CheckBlocks(*first_foo, kDataPageCount, kFirstSignature);

  // 9. Check "a/foo"
  second_foo = env.OpenFile(*dir_a, "foo");
  ASSERT_TRUE(second_foo);
  CheckBlocks(*second_foo, kDataPageCount, kSecondSignature);
}

TEST(FsyncRecoveryTest, RenameDirectoryWithStrictFsync) {
  F2fsTestEnv env(RollForwardOptions());

  // 1. Create "a"
  OpenVnode<Dir> dir = env.CreateDir(env.root(), "a");
  ASSERT_TRUE(dir);
  ASSERT_EQ(dir->SyncFile(false), ZX_OK);

  // 2. Create "a/foo"
  OpenVnode<Dir> first_foo = env.CreateDir(*dir, "foo");
  ASSERT_TRUE(first_foo);
  env.CreateFile(*first_foo, "bar_verification_file").Close();
  ASSERT_EQ(first_foo->SyncFile(false), ZX_OK);

  // 3. Rename "a/foo" to "a/bar"
  Rename(*dir, "foo", *dir, "bar");

  // 4. Create "a/foo"
  OpenVnode<Dir> second_foo = env.CreateDir(*dir, "foo");
  ASSERT_TRUE(second_foo);
  env.CreateFile(*second_foo, "foo_verification_file").Close();

  // 5. Fsync "a/foo"
  // Checkpoint should be performed instead of fsync in STRICT mode
  ASSERT_EQ(CheckpointsByFsync(env.fs(), *second_foo), 1U);
  first_foo.Close();
  second_foo.Close();
  dir.Close();

  // 6. SPO
  env.PowerCut();

  // 7. Remount
  env.Mount();
  dir = env.OpenDir(env.root(), "a");
  ASSERT_TRUE(dir);

  // 8. Find "a/bar"
  first_foo = env.OpenDir(*dir, "bar");
  ASSERT_TRUE(first_foo);
  ASSERT_TRUE(env.OpenFile(*first_foo, "bar_verification_file"));

  // 9. Find "a/foo"
  second_foo = env.OpenDir(*dir, "foo");
  ASSERT_TRUE(second_foo);
  ASSERT_TRUE(env.OpenFile(*second_foo, "foo_verification_file"));
}

TEST(FsyncRecoveryTest, AtomicFsync) {
  F2fsTestEnv env(RollForwardOptions(kSectorCount100MiB));

  // 1. Create file and write data pages.
  const pgoff_t data_page_count = kAddrsPerInode + kAddrsPerBlock * 2 + 1;
  constexpr std::string_view kValidFileName = "valid_fsync_file";
  constexpr std::string_view kInvalidFileName = "invalid_fsync_file";
  OpenVnode<File> valid_file = env.CreateFile(env.root(), kValidFileName);
  ASSERT_TRUE(valid_file);
  AppendBlocks(*valid_file, data_page_count);

  OpenVnode<File> invalid_file = env.CreateFile(env.root(), kInvalidFileName);
  ASSERT_TRUE(invalid_file);
  AppendBlocks(*invalid_file, data_page_count);

  // 2. Fsync file
  const uint64_t checkpoint_ver = CheckpointVer(env.fs());
  // Checkpoint should not be performed instead of fsync
  ASSERT_EQ(CheckpointsByFsync(env.fs(), *valid_file), 0U);
  ASSERT_EQ(CheckpointsByFsync(env.fs(), *invalid_file), 0U);

  // 3. currupt invalid_fsync_file's last dnode page
  block_t last_dnode_blkaddr =
      env.fs().GetSegmentManager().NextFreeBlkAddr(CursegType::kCursegWarmNode) - 1;
  BlockBuffer<Node> node_block;
  env.fs().GetBc().Readblk(last_dnode_blkaddr, &node_block);
  ASSERT_EQ(env.fs().GetSuperblockInfo().GetCheckpointVer(true),
            LeToCpu(node_block->footer.cp_ver));
  ASSERT_EQ(node_block->footer.ino, invalid_file->Ino());
  uint32_t mask = 1 << static_cast<uint32_t>(BitShift::kFsyncBitShift);
  ASSERT_NE(mask & node_block->footer.flag, 0U);

  BlockData dummy_block = {};
  env.fs().GetBc().Writeblk(last_dnode_blkaddr, dummy_block.data());
  valid_file.Close();
  invalid_file.Close();

  // 4. SPO
  env.PowerCut();

  // 5. Remount with roll-forward recovery
  env.Mount();
  ASSERT_EQ(CheckpointVer(env.fs()), checkpoint_ver + 1);

  // 6. Check fsynced file
  // Valid File can be successfully recovered
  valid_file = env.OpenFile(env.root(), kValidFileName);
  ASSERT_TRUE(valid_file);
  CheckBlocks(*valid_file, data_page_count);

  // Currupted invalid file cannot be recovered
  fbl::RefPtr<fs::Vnode> vnode;
  ASSERT_EQ(env.root().Lookup(kInvalidFileName, &vnode), ZX_ERR_NOT_FOUND);
}

TEST(FsyncRecoveryTest, Fdatasync) {
  F2fsTestEnv env(RollForwardOptions(kSectorCount100MiB));

  // 1. Create file
  const pgoff_t data_page_count = kAddrsPerInode + 1;
  OpenVnode<File> file = env.CreateFile(env.root(), "fsync_dnode_file");
  ASSERT_TRUE(file);
  AppendBlocks(*file, data_page_count);
  const ino_t ino = file->Ino();

  size_t out;
  char r_buf[kBlockSize];
  ASSERT_EQ(FileTester::Read(file.get(), r_buf, kBlockSize, kAddrsPerInode * kBlockSize, &out),
            ZX_OK);

  char w_buf[kBlockSize];
  std::memset(w_buf, 0xFF, kBlockSize);
  ASSERT_EQ(FileTester::Write(file.get(), w_buf, kBlockSize, kAddrsPerInode * kBlockSize, &out),
            ZX_OK);

  // 2. Checkpoint
  env.fs().SyncFs(true);

  // 3. Write the last block that causes updates on dnode
  ASSERT_EQ(FileTester::Write(file.get(), r_buf, kBlockSize, kAddrsPerInode * kBlockSize, &out),
            ZX_OK);

  // 4. Request fdatasync() to log the dnode
  ASSERT_EQ(file->SyncFile(true), ZX_OK);
  file.Close();

  // 5. SPO and check blocks to be recovered
  env.PowerCut();
  ASSERT_EQ(env.mount_options().SetValue(MountOption::kDisableRollForward, 1), ZX_OK);
  env.Mount();
  CheckFsyncedFile(env.fs(), ino, 1, 1);

  // 6. SPO and check the recovery
  env.PowerCut();
  ASSERT_EQ(env.mount_options().SetValue(MountOption::kDisableRollForward, 0), ZX_OK);
  env.Mount();
}

TEST(FsyncRecoveryTest, DoubleIndirectFsyncRecovery) {
  F2fsTestEnv env(RollForwardOptions(kSectorCount100MiB));

  // 1. Create file and write a block in the double-indirect subtree.
  // The double-indirect subtree (Level 3) starts at block index 2,075,607.
  constexpr std::string_view kFileName = "fsync_large_file";
  OpenVnode<File> file = env.CreateFile(env.root(), kFileName);
  ASSERT_TRUE(file);

  // Sync the filesystem to checkpoint the newly created file and parent directory.
  // This ensures that the subsequent SyncFile() executes the fast-path roll-forward recovery
  // rather than falling back to a full checkpoint.
  env.fs().SyncFs(true);

  // Write signature data to block 2075607. F2FS supports sparse files, so writing
  // at this offset will allocate the double-indirect path (1 double-indirect,
  // 1 indirect, 1 direct node) without allocating the intermediate data blocks.
  std::vector<uint8_t> w_buf(kBlockSize, 0xAA);
  size_t out;
  const size_t target_offset = 2075607ULL * kBlockSize;
  ASSERT_EQ(FileTester::Write(file.get(), w_buf.data(), kBlockSize, target_offset, &out), ZX_OK);
  ASSERT_EQ(out, kBlockSize);

  // 2. Fsync the file to log the node mappings.
  ASSERT_EQ(file->SyncFile(false), ZX_OK);
  file.Close();

  // 3. Trigger Sudden Power Off (SPO) to simulate crash.
  env.PowerCut();

  // 4. Remount with roll-forward recovery enabled.
  env.Mount();

  // 5. Open the recovered file and verify the signature data at the double-indirect offset.
  file = env.OpenFile(env.root(), kFileName);
  ASSERT_TRUE(file);

  std::vector<uint8_t> r_buf(kBlockSize, 0);
  FileTester::ReadFromFile(file.get(), r_buf.data(), kBlockSize, target_offset);

  // On the broken codebase, the direct node page was not fsynced due to classification
  // inversion, so the block was never logged and will recover as a sparse hole (all zeroes).
  EXPECT_EQ(std::memcmp(r_buf.data(), w_buf.data(), kBlockSize), 0)
      << "Signature data at double-indirect offset was not recovered!";
}

TEST(RollForwardRecoveryTest, CorruptBlockAddressDuringRecovery) {
  F2fsTestEnv env(RollForwardOptions());

  // 1. Create file and write 2 blocks.
  constexpr std::string_view kFileName = "corrupt_file";
  OpenVnode<File> file = env.CreateFile(env.root(), kFileName);
  ASSERT_TRUE(file);

  char buf0[kBlockSize];
  std::memset(buf0, 0xAA, sizeof(buf0));
  char buf1[kBlockSize];
  std::memset(buf1, 0xBB, sizeof(buf1));
  size_t out;
  ASSERT_EQ(FileTester::Write(file.get(), buf0, sizeof(buf0), 0, &out), ZX_OK);
  ASSERT_EQ(FileTester::Write(file.get(), buf1, sizeof(buf1), kBlockSize, &out), ZX_OK);

  // 2. Fsync file to write the warm node page with both data block pointers.
  block_t fsync_node_blkaddr =
      env.fs().GetSegmentManager().NextFreeBlkAddr(CursegType::kCursegWarmNode);
  ASSERT_EQ(file->SyncFile(false), ZX_OK);
  file.Close();

  // 3. Trigger SPO
  env.PowerCut();

  // 4. Corrupt block 0's address pointer with an out-of-bounds block address, leaving block 1
  // valid.
  BlockBuffer block;
  env.device().Readblk(fsync_node_blkaddr, &block);
  Node *corrupt_node = block.get<Node>();
  corrupt_node->i.i_addr[0] = CpuToLe(0xFFFFFFFEu);  // Out of bounds block address
  env.device().Writeblk(fsync_node_blkaddr, &block);

  // 5. Remount with roll-forward recovery enabled. Must not crash or OOB access.
  env.Mount();

  // 6. Verify that valid block 1 was recovered successfully despite block 0 being corrupted.
  file = env.OpenFile(env.root(), kFileName);
  ASSERT_TRUE(file);

  char read_buf[kBlockSize];
  FileTester::ReadFromFile(file.get(), read_buf, kBlockSize, kBlockSize);
  EXPECT_EQ(std::memcmp(read_buf, buf1, kBlockSize), 0);
}

// The parameter is the number of node blocks in a loop.
class LoopedNodeChainTest : public testing::TestWithParam<size_t> {};

TEST_P(LoopedNodeChainTest, SkipRecovery) {
  F2fsTestEnv env(RollForwardOptions());

  // 1. Create files, and fsync each of them to write its node block.
  std::vector<std::string> names;
  std::vector<block_t> node_blkaddrs;
  for (size_t i = 0; i < GetParam(); ++i) {
    names.push_back("file" + std::to_string(i));
    OpenVnode<File> file = env.CreateFile(env.root(), names.back());
    ASSERT_TRUE(file);

    char buf[kBlockSize];
    std::memset(buf, 0xAA, sizeof(buf));
    size_t out;
    ASSERT_EQ(FileTester::Write(file.get(), buf, sizeof(buf), 0, &out), ZX_OK);
    node_blkaddrs.push_back(
        env.fs().GetSegmentManager().NextFreeBlkAddr(CursegType::kCursegWarmNode));
    ASSERT_EQ(file->SyncFile(false), ZX_OK);
  }

  // 2. Trigger SPO
  env.PowerCut();

  // 3. Every node block points to the next one. Make the last node block point to the first one.
  BlockBuffer<Node> node_block;
  for (size_t i = 0; i + 1 < node_blkaddrs.size(); ++i) {
    ASSERT_EQ(env.device().Readblk(node_blkaddrs[i], &node_block), ZX_OK);
    ASSERT_EQ(LeToCpu(node_block->footer.next_blkaddr), node_blkaddrs[i + 1]);
  }
  ASSERT_EQ(env.device().Readblk(node_blkaddrs.back(), &node_block), ZX_OK);
  node_block->footer.next_blkaddr = CpuToLe(node_blkaddrs.front());
  ASSERT_EQ(env.device().Writeblk(node_blkaddrs.back(), &node_block), ZX_OK);

  // 4. Remount with roll-forward recovery enabled. It finds the loop and recovers no files.
  env.Mount();

  for (const auto &name : names) {
    fbl::RefPtr<fs::Vnode> vnode;
    ASSERT_EQ(env.root().Lookup(name, &vnode), ZX_ERR_NOT_FOUND);
  }
}

INSTANTIATE_TEST_SUITE_P(LoopedNodeChainTest, LoopedNodeChainTest, testing::Values(1, 2));
}  // namespace
}  // namespace f2fs
