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
  std::vector<TestFile> files;
  std::vector<nid_t> inos;
  for (uint32_t i = 0; i < kOrphanCnt; ++i) {
    files.push_back(env.root().CreateFile("orphan_" + std::to_string(i)));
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
    ASSERT_EQ(env.root()->Unlink(file->GetNameView(), false), ZX_OK);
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

using OrphanTest = F2fsTest;

TEST_F(OrphanTest, VnodeSet) {
  uint32_t inode_count = 100;
  std::vector<uint32_t> inos(inode_count);
  std::iota(inos.begin(), inos.end(), 0);

  for (auto ino : inos) {
    fs().AddToVnodeSet(VnodeSet::kOrphan, ino);
  }
  ASSERT_EQ(fs().GetVnodeSetSize(VnodeSet::kOrphan), inode_count);

  // Duplicate ino insertion
  fs().AddToVnodeSet(VnodeSet::kOrphan, 1);
  fs().AddToVnodeSet(VnodeSet::kOrphan, 2);
  fs().AddToVnodeSet(VnodeSet::kOrphan, 3);
  fs().AddToVnodeSet(VnodeSet::kOrphan, 4);
  ASSERT_EQ(fs().GetVnodeSetSize(VnodeSet::kOrphan), inode_count);

  fs().RemoveFromVnodeSet(VnodeSet::kOrphan, 10);
  ASSERT_EQ(fs().GetVnodeSetSize(VnodeSet::kOrphan), inode_count - 1);

  ASSERT_FALSE(fs().FindVnodeSet(VnodeSet::kOrphan, 10));
  ASSERT_TRUE(fs().FindVnodeSet(VnodeSet::kOrphan, 11));
  fs().AddToVnodeSet(VnodeSet::kOrphan, 10);

  std::vector<uint32_t> tmp_inos;
  fs().ForAllVnodeSet(VnodeSet::kOrphan, [&tmp_inos](nid_t ino) { tmp_inos.push_back(ino); });
  ASSERT_TRUE(std::equal(inos.begin(), inos.end(), tmp_inos.begin()));

  for (auto ino : inos) {
    fs().RemoveFromVnodeSet(VnodeSet::kOrphan, ino);
  }
}

TEST_F(OrphanTest, UnlinkDeferredByNodeReference) {
  SuperblockInfo &superblock_info = fs().GetSuperblockInfo();
  ASSERT_EQ(superblock_info.GetValidInodeCount(), 1U);
  ASSERT_EQ(superblock_info.GetValidNodeCount(), 1U);
  ASSERT_EQ(fs().GetVnodeSetSize(VnodeSet::kOrphan), 0U);

  TestFile file = root().CreateFile("orphan_node_ref");
  ASSERT_TRUE(file);
  const nid_t ino = file->Ino();
  std::vector<uint8_t> data(kBlockSize, 0xAB);
  file.Append(data.data(), data.size());
  ASSERT_EQ(file->SyncFile(false), ZX_OK);
  file.Close();

  fbl::RefPtr<fs::Vnode> child;
  ASSERT_EQ(root()->Lookup("orphan_node_ref", &child), ZX_OK);
  auto vnode = fbl::RefPtr<VnodeF2fs>::Downcast(std::move(child));
  vnode->OpenNodeReference();
  vnode->OpenNodeReference();

  ASSERT_EQ(root()->Unlink("orphan_node_ref", false), ZX_OK);
  ASSERT_EQ(vnode->GetLinkCount(), 0U);

  // Open node references must keep the unlinked vnode from being purged.
  EXPECT_TRUE(vnode->TestFlag(InodeInfoFlag::kOrphan));
  EXPECT_FALSE(vnode->TestFlag(InodeInfoFlag::kNoAlloc));
  EXPECT_TRUE(fs().FindVnodeSet(VnodeSet::kOrphan, ino));
  EXPECT_EQ(superblock_info.GetValidInodeCount(), 2U);
  EXPECT_EQ(superblock_info.GetValidNodeCount(), 2U);
  EXPECT_GT(vnode->GetBlockCount(), 0U);
  NodeInfo ni;
  fs().GetNodeManager().GetNodeInfo(ino, ni);
  EXPECT_NE(ni.blk_addr, kNullAddr);

  // Closing one node reference must not purge while another remains open.
  ASSERT_EQ(vnode->CloseNodeReference(), ZX_OK);
  EXPECT_FALSE(vnode->TestFlag(InodeInfoFlag::kNoAlloc));
  EXPECT_TRUE(fs().FindVnodeSet(VnodeSet::kOrphan, ino));
  EXPECT_EQ(superblock_info.GetValidInodeCount(), 2U);
  EXPECT_EQ(superblock_info.GetValidNodeCount(), 2U);
  EXPECT_GT(vnode->GetBlockCount(), 0U);

  // Closing the final node reference drops open_count() to zero and purges the orphan.
  ASSERT_EQ(vnode->CloseNodeReference(), ZX_OK);
  EXPECT_TRUE(vnode->TestFlag(InodeInfoFlag::kNoAlloc));
  EXPECT_FALSE(fs().FindVnodeSet(VnodeSet::kOrphan, ino));
  EXPECT_EQ(superblock_info.GetValidInodeCount(), 1U);
  EXPECT_EQ(superblock_info.GetValidNodeCount(), 1U);
  EXPECT_EQ(vnode->GetBlockCount(), 0U);
  fs().GetNodeManager().GetNodeInfo(ino, ni);
  EXPECT_EQ(ni.blk_addr, kNullAddr);
}

}  // namespace
}  // namespace f2fs
