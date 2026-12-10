// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/syslog/cpp/macros.h>

#include <algorithm>
#include <cstddef>
#include <numeric>
#include <vector>

#include <gtest/gtest.h>

#include "src/storage/f2fs/f2fs.h"
#include "src/storage/f2fs/test/unit/test_env.h"
#include "src/storage/lib/block_client/cpp/fake_block_device.h"
#include "unit_lib.h"

namespace f2fs {
namespace {

constexpr uint32_t kOrphanCnt = 10;

TEST(OrphanInode, RecoverOrphanInode) {
  F2fsTestEnv env;
  SuperblockInfo &superblock_info = env.fs().GetSuperblockInfo();
  ASSERT_FALSE(superblock_info.TestCpFlags(CpFlag::kCpOrphanPresentFlag));
  ASSERT_EQ(superblock_info.GetValidInodeCount(), 1U);
  ASSERT_EQ(superblock_info.GetValidNodeCount(), 1U);
  ASSERT_EQ(superblock_info.GetValidBlockCount(), 2U);

  // 1. Create files
  std::vector<OpenVnode<File>> files;
  std::vector<nid_t> inos;
  for (uint32_t i = 0; i < kOrphanCnt; ++i) {
    files.push_back(env.CreateFile(env.root(), "orphan_" + std::to_string(i)));
    ASSERT_TRUE(files.back());
    ASSERT_EQ(files.back()->GetLinkCount(), 1U);
    inos.push_back(files.back()->Ino());
  }
  ASSERT_EQ(superblock_info.GetValidInodeCount(), kOrphanCnt + 1);
  ASSERT_EQ(superblock_info.GetValidNodeCount(), kOrphanCnt + 1);
  ASSERT_EQ(superblock_info.GetValidBlockCount(), kOrphanCnt + 2);

  // 2. Make orphan inodes
  ASSERT_EQ(env.fs().GetVnodeSetSize(VnodeSet::kOrphan), 0U);
  for (const auto &file : files) {
    ASSERT_EQ(env.root().Unlink(file->GetNameView(), false), ZX_OK);
    ASSERT_EQ(file->GetLinkCount(), 0U);
  }
  ASSERT_EQ(env.fs().GetVnodeSetSize(VnodeSet::kOrphan), kOrphanCnt);

  env.fs().SyncFs();
  ASSERT_EQ(env.fs().GetVnodeSetSize(VnodeSet::kOrphan), 0U);

  // 3. Sudden power off
  files.clear();
  env.PowerCut();

  // 4. Remount and purge orphan inodes
  env.Mount();
  ASSERT_EQ(env.fs().GetVnodeSetSize(VnodeSet::kOrphan), 0U);
  ASSERT_EQ(env.fs().GetSuperblockInfo().GetValidInodeCount(), 1U);
  ASSERT_EQ(env.fs().GetSuperblockInfo().GetValidNodeCount(), 1U);
  ASSERT_EQ(env.fs().GetSuperblockInfo().GetValidBlockCount(), 2U);

  // Check Orphan nids has been freed
  for (nid_t ino : inos) {
    NodeInfo ni;
    env.fs().GetNodeManager().GetNodeInfo(ino, ni);
    ASSERT_EQ(ni.blk_addr, kNullAddr);
  }
}

using OrphanTest = F2fsFakeDevTestFixture;

TEST_F(OrphanTest, VnodeSet) {
  uint32_t inode_count = 100;
  std::vector<uint32_t> inos(inode_count);
  std::iota(inos.begin(), inos.end(), 0);

  for (auto ino : inos) {
    fs_->AddToVnodeSet(VnodeSet::kOrphan, ino);
  }
  ASSERT_EQ(fs_->GetVnodeSetSize(VnodeSet::kOrphan), inode_count);

  // Duplicate ino insertion
  fs_->AddToVnodeSet(VnodeSet::kOrphan, 1);
  fs_->AddToVnodeSet(VnodeSet::kOrphan, 2);
  fs_->AddToVnodeSet(VnodeSet::kOrphan, 3);
  fs_->AddToVnodeSet(VnodeSet::kOrphan, 4);
  ASSERT_EQ(fs_->GetVnodeSetSize(VnodeSet::kOrphan), inode_count);

  fs_->RemoveFromVnodeSet(VnodeSet::kOrphan, 10);
  ASSERT_EQ(fs_->GetVnodeSetSize(VnodeSet::kOrphan), inode_count - 1);

  ASSERT_FALSE(fs_->FindVnodeSet(VnodeSet::kOrphan, 10));
  ASSERT_TRUE(fs_->FindVnodeSet(VnodeSet::kOrphan, 11));
  fs_->AddToVnodeSet(VnodeSet::kOrphan, 10);

  std::vector<uint32_t> tmp_inos;
  fs_->ForAllVnodeSet(VnodeSet::kOrphan, [&tmp_inos](nid_t ino) { tmp_inos.push_back(ino); });
  ASSERT_TRUE(std::equal(inos.begin(), inos.end(), tmp_inos.begin()));

  for (auto ino : inos) {
    fs_->RemoveFromVnodeSet(VnodeSet::kOrphan, ino);
  }
}

}  // namespace
}  // namespace f2fs
