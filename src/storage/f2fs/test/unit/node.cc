// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/syslog/cpp/macros.h>

#include <initializer_list>
#include <numeric>
#include <utility>
#include <vector>

#include <gtest/gtest.h>

#include "src/storage/f2fs/f2fs.h"
#include "src/storage/f2fs/test/unit/test_env.h"
#include "src/storage/lib/block_client/cpp/fake_block_device.h"
#include "unit_lib.h"

namespace f2fs {
namespace {

constexpr uint32_t kMaxNodeCnt = 10;

// It creates |count| files in |dir|, whose names are |prefix| followed by a number from zero. It
// adds the files to |files|, and their inode numbers to |inos|.
void CreateFiles(const TestDir &dir, const std::string &prefix, std::vector<TestFile> &files,
                 std::vector<uint32_t> &inos, size_t count) {
  for (size_t i = 0; i < count; ++i) {
    TestFile file = dir.CreateFile(prefix + std::to_string(i));
    ASSERT_TRUE(file);
    inos.push_back(file->Ino());
    files.push_back(std::move(file));
  }
}

void CheckDnodePage(NodePage &page, nid_t exp_nid) {
  ASSERT_EQ(page.NidOfNode(), exp_nid);
  ASSERT_EQ(page.GetBlockAddr(1U), 0U);
}

class NodeManagerTest : public F2fsTest {
 protected:
  NodeManagerTest() : F2fsTest(TestEnvOptions{.fsck_on_exit = false}) {}
};

zx_status_t GetLockedDnodePage(VnodeF2fs &vnode, pgoff_t index, LockedPage *out) {
  auto path_or = vnode.GetNodePath(index);
  if (path_or.is_error()) {
    return path_or.error_value();
  }
  auto page_or = vnode.fs()->GetNodeManager().GetLockedDnodePage(*path_or, vnode.IsDir());
  if (page_or.is_ok()) {
    *out = std::move(*page_or);
  }
  vnode.AddBlocks(path_or->num_new_nodes);
  return page_or.status_value();
}

// A file offset that maps to a level-2 (single-indirect) path:
// inode -> indirect (kNodeInd1Block) -> direct -> data.
constexpr pgoff_t kLevel2Index = kAddrsPerInode + kAddrsPerBlock * 2;

// The node path to kLevel2Index plus the real intermediate IndirectNode nid and its
// child DirectNode nid, as produced by BuildLevel2Tree().
struct Level2Tree {
  NodePath path;
  nid_t indirect_nid = 0;
  nid_t direct_nid = 0;
};

// Allocates a level-2 block map for |vnode| and fills |*out|, verifying the node types so
// that a caller's later corruption is meaningful. Wrap calls in ASSERT_NO_FATAL_FAILURE so
// an inner assertion failure propagates to the test.
void BuildLevel2Tree(VnodeF2fs &vnode, Level2Tree *out) {
  {
    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(vnode, kLevel2Index, &dnode_page), ZX_OK);
  }

  auto path_or = vnode.GetNodePath(kLevel2Index);
  ASSERT_TRUE(path_or.is_ok());
  ASSERT_EQ(path_or->depth, static_cast<size_t>(2));

  NodeManager &node_manager = vnode.fs()->GetNodeManager();
  {
    LockedPage ipage;
    ASSERT_EQ(node_manager.GetNodePage(vnode.Ino(), &ipage), ZX_OK);
    out->indirect_nid = ipage.GetPage<NodePage>().GetNid(path_or->offset_in_node[0]);
  }
  {
    LockedPage ind_page;
    ASSERT_EQ(node_manager.GetNodePage(out->indirect_nid, &ind_page), ZX_OK);
    ASSERT_FALSE(ind_page.GetPage<NodePage>().IsDnode());
    out->direct_nid = ind_page.GetPage<NodePage>().GetNid(path_or->offset_in_node[1]);
  }
  {
    LockedPage dir_page;
    ASSERT_EQ(node_manager.GetNodePage(out->direct_nid, &dir_page), ZX_OK);
    ASSERT_TRUE(dir_page.GetPage<NodePage>().IsDnode());
  }

  out->path = *path_or;
}

void FaultInjectToDnodeAndTruncate(NodeManager &node_manager, VnodeF2fs &vnode, pgoff_t page_index,
                                   block_t fault_address,
                                   zx_status_t exception_type) TA_NO_THREAD_SAFETY_ANALYSIS {
  ino_t node_id;
  {
    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(vnode, page_index, &dnode_page), ZX_OK);
    node_id = dnode_page.GetPage<NodePage>().NidOfNode();
  }
  block_t temp_block_address;

  // Write out dirty nodes to allocate lba
  vnode.fs()->GetNodeVnode().Writeback(true, true);
  MapTester::GetCachedNatEntryBlockAddress(node_manager, node_id, temp_block_address);
  vnode.fs()->GetNodeVnode().InvalidatePages();

  // Set fault_address to the NAT entry
  MapTester::SetCachedNatEntryBlockAddress(node_manager, node_id, fault_address);

  ASSERT_EQ(vnode.TruncateInodeBlocks(page_index), exception_type);

  // Restore the NAT entry
  MapTester::SetCachedNatEntryBlockAddress(node_manager, node_id, temp_block_address);

  // Retry truncate
  vnode.fs()->GetNodeVnode().InvalidatePages();
  ASSERT_EQ(vnode.TruncateInodeBlocks(page_index), ZX_OK);
}

TEST_F(NodeManagerTest, NatCache) {
  NodeManager &node_manager = fs().GetNodeManager();

  size_t num_tree = 0, num_clean = 0, num_dirty = 0;

  // 1. Check NAT cache is empty
  MapTester::GetNatCacheEntryCount(node_manager, num_tree, num_clean, num_dirty);
  ASSERT_EQ(num_tree, 1UL);
  ASSERT_EQ(num_clean, 1UL);  // root inode
  ASSERT_EQ(num_dirty, 0UL);

  // 2. Check NAT entry is cached in dirty NAT entries list
  std::vector<TestFile> vnodes;
  std::vector<uint32_t> inos;

  // Fill NAT cache
  CreateFiles(root(), "NATCache_", vnodes, inos, kMaxNodeCnt);
  ASSERT_EQ(vnodes.size(), kMaxNodeCnt);
  ASSERT_EQ(inos.size(), kMaxNodeCnt);

  MapTester::GetNatCacheEntryCount(node_manager, num_tree, num_clean, num_dirty);
  ASSERT_EQ(num_tree, static_cast<size_t>(kMaxNodeCnt + 1));
  ASSERT_EQ(num_clean, static_cast<size_t>(1));
  ASSERT_EQ(num_dirty, static_cast<size_t>(kMaxNodeCnt));
  ASSERT_EQ(node_manager.GetNatCount(), static_cast<nid_t>(kMaxNodeCnt + 1));

  // Lookup NAT cache
  for (auto ino : inos) {
    NodeInfo ni;
    ASSERT_TRUE(MapTester::IsCachedNat(node_manager, ino));
    fs().GetNodeManager().GetNodeInfo(ino, ni);
    ASSERT_EQ(ni.nid, ino);
  }

  // Move dirty entries to clean entries
  fs().SyncFs();

  // 3. Check NAT entry is cached in clean NAT entries list
  MapTester::GetNatCacheEntryCount(node_manager, num_tree, num_clean, num_dirty);
  ASSERT_EQ(num_tree, static_cast<size_t>(kMaxNodeCnt + 1));
  ASSERT_EQ(num_clean, static_cast<size_t>(kMaxNodeCnt + 1));
  ASSERT_EQ(num_dirty, static_cast<size_t>(0));
  ASSERT_EQ(node_manager.GetNatCount(), static_cast<nid_t>(kMaxNodeCnt + 1));

  // Lookup NAT cache
  for (auto ino : inos) {
    NodeInfo ni;
    ASSERT_TRUE(MapTester::IsCachedNat(node_manager, ino));
    fs().GetNodeManager().GetNodeInfo(ino, ni);
    ASSERT_EQ(ni.nid, ino);
  }

  // 4. Flush all NAT cache entries
  MapTester::RemoveAllNatEntries(node_manager);
  ASSERT_EQ(node_manager.GetNatCount(), static_cast<uint32_t>(0));

  CursegInfo *curseg =
      fs().GetSegmentManager().CURSEG_I(CursegType::kCursegHotData);  // NAT Journal
  SummaryBlock *sum = curseg->sum_blk.get();
  ASSERT_EQ(GetSumType(&sum->footer), kSumTypeData);

  MapTester::GetNatCacheEntryCount(node_manager, num_tree, num_clean, num_dirty);
  ASSERT_EQ(num_tree, static_cast<size_t>(0));
  ASSERT_EQ(num_clean, static_cast<size_t>(0));
  ASSERT_EQ(num_dirty, static_cast<size_t>(0));
  ASSERT_EQ(NatsInCursum(*sum), static_cast<int>(kMaxNodeCnt + 1));

  // Lookup NAT journal
  for (auto ino : inos) {
    NodeInfo ni;
    ASSERT_FALSE(MapTester::IsCachedNat(node_manager, ino));
    fs().GetNodeManager().GetNodeInfo(ino, ni);
    ASSERT_EQ(ni.nid, ino);
  }

  // 5. Check NAT cache miss and journal miss
  std::vector<uint32_t> journal_inos;

  // Fill NAT cache with journal size -2
  // Root inode NAT(nid=4) is duplicated in cache and journal, so we need to keep two empty NAT
  // entries
  CreateFiles(root(), "NATJournal_", vnodes, journal_inos, kNatJournalEntries - kMaxNodeCnt - 2);
  ASSERT_EQ(vnodes.size(), kNatJournalEntries - 2);
  ASSERT_EQ(inos.size() + journal_inos.size(), kNatJournalEntries - 2);

  // Fill NAT journal
  fs().SyncFs();
  ASSERT_EQ(NatsInCursum(*sum), static_cast<int>(kNatJournalEntries - 1));

  // Fill NAT cache over journal size
  CreateFiles(root(), "NATJournalFlush_", vnodes, journal_inos, 2);
  ASSERT_EQ(vnodes.size(), kNatJournalEntries);
  ASSERT_EQ(inos.size() + journal_inos.size(), kNatJournalEntries);

  // Flush NAT journal
  fs().SyncFs();
  ASSERT_EQ(NatsInCursum(*sum), static_cast<int>(0));

  // Flush NAT cache
  MapTester::RemoveAllNatEntries(node_manager);
  ASSERT_EQ(node_manager.GetNatCount(), static_cast<uint32_t>(0));

  // Check NAT cache empty
  MapTester::GetNatCacheEntryCount(node_manager, num_tree, num_clean, num_dirty);
  ASSERT_EQ(num_tree, static_cast<size_t>(0));
  ASSERT_EQ(num_clean, static_cast<size_t>(0));
  ASSERT_EQ(num_dirty, static_cast<size_t>(0));
  ASSERT_EQ(node_manager.GetNatCount(), static_cast<nid_t>(0));

  // Read NAT block
  for (auto ino : inos) {
    NodeInfo ni;
    ASSERT_FALSE(MapTester::IsCachedNat(node_manager, ino));
    fs().GetNodeManager().GetNodeInfo(ino, ni);
    ASSERT_EQ(ni.nid, ino);
  }

  MapTester::GetNatCacheEntryCount(node_manager, num_tree, num_clean, num_dirty);
  ASSERT_EQ(num_tree, static_cast<size_t>(10));
  ASSERT_EQ(num_clean, static_cast<size_t>(10));
  ASSERT_EQ(num_dirty, static_cast<size_t>(0));
  ASSERT_EQ(node_manager.GetNatCount(), static_cast<nid_t>(10));

  // Shrink nat cache to reduce memory usage (test TryToFreeNats())
  MapTester::SetNatCount(node_manager, node_manager.GetNatCount() + kNmWoutThreshold * 3);
  fs().SyncFs();

  MapTester::GetNatCacheEntryCount(node_manager, num_tree, num_clean, num_dirty);
  ASSERT_EQ(num_tree, static_cast<size_t>(0));
  ASSERT_EQ(num_clean, static_cast<size_t>(0));
  ASSERT_EQ(node_manager.GetNatCount(), static_cast<uint32_t>(kNmWoutThreshold * 3));
  MapTester::SetNatCount(node_manager, 0);
}

TEST_F(NodeManagerTest, CacheNatEntryDoesNotOverwriteExistingEntry) {
  NodeManager &node_manager = fs().GetNodeManager();

  std::vector<TestFile> vnodes;
  std::vector<uint32_t> inos;
  CreateFiles(root(), "CacheNatRace_", vnodes, inos, 1);
  ASSERT_EQ(inos.size(), 1u);
  const nid_t ino = inos[0];

  NodeInfo before_ni;
  ASSERT_EQ(node_manager.GetNodeInfo(ino, before_ni), ZX_OK);
  ASSERT_EQ(before_ni.blk_addr, kNewAddr);
  ASSERT_FALSE(node_manager.IsCheckpointedNode(ino));

  // Simulate a concurrent GetNodeInfo() cache miss attempting to cache a stale on-disk RawNatEntry
  // after SetNodeAddr() has already inserted a dirty entry in nat_cache_.
  RawNatEntry stale_raw_entry = {
      .version = static_cast<uint8_t>(before_ni.version + 1),
      .ino = ino,
      .block_addr = kNullAddr,
  };
  MapTester::CacheNatEntry(node_manager, ino, stale_raw_entry);

  NodeInfo after_ni;
  ASSERT_EQ(node_manager.GetNodeInfo(ino, after_ni), ZX_OK);
  EXPECT_EQ(after_ni.blk_addr, before_ni.blk_addr);
  EXPECT_EQ(after_ni.version, before_ni.version);
  EXPECT_FALSE(node_manager.IsCheckpointedNode(ino));

  ASSERT_EQ(fs().SyncFs(), ZX_OK);
  EXPECT_TRUE(node_manager.IsCheckpointedNode(ino));
}

TEST_F(NodeManagerTest, FreeNid) {
  NodeManager &node_manager = fs().GetNodeManager();
  auto init_fcnt = node_manager.GetFreeNidCount();

  nid_t nid = MapTester::ScanFreeNidList(node_manager);
  // |nid| is the last element in free nid tree.
  ASSERT_EQ(nid + 1, node_manager.GetNextScanNid());

  auto nid_or = fs().GetNodeManager().AllocNid();
  ASSERT_TRUE(nid_or.is_ok());
  ASSERT_EQ(nid_or, static_cast<nid_t>(4));
  ASSERT_EQ(node_manager.GetFreeNidCount(), init_fcnt - 1);

  nid = MapTester::GetNextFreeNidInList(node_manager);
  ASSERT_EQ(nid, static_cast<nid_t>(5));

  nid_or = fs().GetNodeManager().AllocNid();
  ASSERT_TRUE(nid_or.is_ok());
  ASSERT_EQ(*nid_or, static_cast<nid_t>(5));
  ASSERT_EQ(node_manager.GetFreeNidCount(), init_fcnt - 2);

  fs().GetNodeManager().AddFreeNid(*nid_or);
  nid = MapTester::GetNextFreeNidInList(node_manager);
  ASSERT_EQ(nid, static_cast<nid_t>(5));
}

TEST_F(NodeManagerTest, BuildFreeNidsSkipsAllocatedNids) {
  NodeManager &node_manager = fs().GetNodeManager();

  // Allocate multiple inodes without checkpointing so their NAT entries are dirty in nat_cache_
  // (blk_addr != kNullAddr) while still kNullAddr in the on-disk NAT block.
  std::vector<TestFile> vnodes;
  std::vector<uint32_t> inos;
  CreateFiles(root(), "BuildFreeNids_", vnodes, inos, kMaxNodeCnt);
  ASSERT_EQ(inos.size(), kMaxNodeCnt);

  // Drain all currently cached free NIDs and rewind the scan cursor so the next AllocNid() call
  // triggers BuildFreeNids() over the NAT block containing the uncheckpointed inodes.
  while (node_manager.GetFreeNidCount() > 0) {
    ASSERT_TRUE(node_manager.AllocNid().is_ok());
  }
  node_manager.SetNextScanNid(0);

  zx::result nid_or = node_manager.AllocNid();
  ASSERT_TRUE(nid_or.is_ok());
  EXPECT_EQ(*nid_or, inos.back() + 1);

  std::unordered_set<nid_t> inuse_nids(inos.begin(), inos.end());
  MapTester::CheckNidsInuse(&fs(), inuse_nids);
}

TEST_F(NodeManagerTest, NextFreeNid) {
  NodeManager &node_manager = fs().GetNodeManager();

  // It is the nid that AllocNid() allocates next.
  zx::result next_nid = node_manager.GetNextFreeNid();
  ASSERT_TRUE(next_nid.is_ok());
  zx::result nid = node_manager.AllocNid();
  ASSERT_TRUE(nid.is_ok());
  ASSERT_EQ(*nid, *next_nid);

  // It is not available when the free nid tree is empty.
  while (node_manager.GetFreeNidCount() > 0) {
    ASSERT_TRUE(node_manager.AllocNid().is_ok());
  }
  ASSERT_EQ(node_manager.GetNextFreeNid().status_value(), ZX_ERR_NO_RESOURCES);
}

TEST_F(NodeManagerTest, NodePage) TA_NO_THREAD_SAFETY_ANALYSIS {
  // Alloc Inode
  TestFile vnode = env_.CreateFileWithoutParent();
  ASSERT_TRUE(vnode);
  ASSERT_TRUE(vnode->NewInodePage().is_ok());

  NodeManager &node_manager = fs().GetNodeManager();
  uint64_t free_node_cnt = node_manager.GetFreeNidCount();

  // Inode block
  //   |- direct node
  //   |- direct node
  //   |- indirect node
  //   |            `- direct node
  //   |- indirect node
  //   |            `- direct node
  //   `- double indirect node
  //                `- indirect node
  //                      `- direct node

  // Check inode (level 0)
  nid_t node_nid = vnode->Ino();
  const pgoff_t direct_index = 1;
  {
    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, direct_index, &dnode_page), ZX_OK);
    CheckDnodePage(dnode_page.GetPage<NodePage>(), node_nid);
  }

  {
    auto path_or = vnode->GetNodePath(direct_index);
    ASSERT_TRUE(path_or.is_ok());
    auto dnode_page_or = fs().GetNodeManager().FindLockedDnodePage(*path_or);
    ASSERT_TRUE(dnode_page_or.is_ok());
    CheckDnodePage((*dnode_page_or).GetPage<NodePage>(), node_nid);
  }
  ASSERT_EQ(node_manager.GetFreeNidCount(), free_node_cnt);

  // Check direct node (level 1)
  node_nid += 1;
  const pgoff_t indirect_index_lv1 = direct_index + kAddrsPerInode;

  {
    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, indirect_index_lv1, &dnode_page), ZX_OK);
    CheckDnodePage(dnode_page.GetPage<NodePage>(), node_nid);
  }

  {
    auto path_or = vnode->GetNodePath(indirect_index_lv1);
    ASSERT_TRUE(path_or.is_ok());
    auto dnode_page_or = fs().GetNodeManager().FindLockedDnodePage(*path_or);
    ASSERT_TRUE(dnode_page_or.is_ok());
    CheckDnodePage((*dnode_page_or).GetPage<NodePage>(), node_nid);
  }
  ASSERT_EQ(node_manager.GetFreeNidCount(), free_node_cnt -= 1);

  // Check indirect node (level 2)
  node_nid += 2;
  const pgoff_t direct_blks = kAddrsPerBlock;
  const pgoff_t indirect_index_lv2 = indirect_index_lv1 + direct_blks * 2;

  {
    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, indirect_index_lv2, &dnode_page), ZX_OK);
    CheckDnodePage(dnode_page.GetPage<NodePage>(), node_nid);
  }

  {
    auto path_or = vnode->GetNodePath(indirect_index_lv2);
    ASSERT_TRUE(path_or.is_ok());
    auto dnode_page_or = fs().GetNodeManager().FindLockedDnodePage(*path_or);
    ASSERT_TRUE(dnode_page_or.is_ok());
    CheckDnodePage((*dnode_page_or).GetPage<NodePage>(), node_nid);
  }
  ASSERT_EQ(node_manager.GetFreeNidCount(), free_node_cnt -= 2);

  // Check second indirect node (level 2)
  node_nid += 2;
  const pgoff_t indirect_blks = static_cast<const pgoff_t>(kAddrsPerBlock) * kNidsPerBlock;

  {
    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, indirect_index_lv2 + indirect_blks, &dnode_page), ZX_OK);
    CheckDnodePage(dnode_page.GetPage<NodePage>(), node_nid);
  }

  {
    auto path_or = vnode->GetNodePath(indirect_index_lv2 + indirect_blks);
    ASSERT_TRUE(path_or.is_ok());
    auto dnode_page_or = fs().GetNodeManager().FindLockedDnodePage(*path_or);
    ASSERT_TRUE(dnode_page_or.is_ok());
    CheckDnodePage((*dnode_page_or).GetPage<NodePage>(), node_nid);
  }
  ASSERT_EQ(node_manager.GetFreeNidCount(), free_node_cnt -= 2);

  // Check double indirect node (level 3)
  node_nid += 3;
  pgoff_t indirect_index_lv3 = indirect_index_lv2 + indirect_blks * 2;

  {
    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, indirect_index_lv3, &dnode_page), ZX_OK);
    CheckDnodePage(dnode_page.GetPage<NodePage>(), node_nid);
  }

  {
    auto path_or = vnode->GetNodePath(indirect_index_lv3);
    ASSERT_TRUE(path_or.is_ok());
    auto dnode_page_or = fs().GetNodeManager().FindLockedDnodePage(*path_or);
    ASSERT_TRUE(dnode_page_or.is_ok());
    CheckDnodePage((*dnode_page_or).GetPage<NodePage>(), node_nid);
  }
  ASSERT_EQ(node_manager.GetFreeNidCount(), free_node_cnt -= 3);

  vnode->SetBlockCount(0);
}

TEST_F(NodeManagerTest, NodePageExceptionCase) TA_NO_THREAD_SAFETY_ANALYSIS {
  // Alloc Inode
  TestFile vnode = env_.CreateFileWithoutParent();
  ASSERT_TRUE(vnode);
  ASSERT_TRUE(vnode->NewInodePage().is_ok());

  NodeManager &node_manager = fs().GetNodeManager();
  SuperblockInfo &superblock_info = fs().GetSuperblockInfo();

  // Inode block
  //   |- direct node
  //   |- direct node
  //   |- indirect node
  //   |            `- direct node
  //   |- indirect node
  //   |            `- direct node
  //   `- double indirect node
  //                `- indirect node
  //                      `- direct node

  // Check inode (level 0)
  const pgoff_t direct_index = 1;
  const pgoff_t direct_blks = kAddrsPerBlock;
  const pgoff_t indirect_blks = static_cast<const pgoff_t>(kAddrsPerBlock) * kNidsPerBlock;
  const pgoff_t indirect_index_lv1 = direct_index + kAddrsPerInode;
  const pgoff_t indirect_index_lv2 = indirect_index_lv1 + direct_blks * 2;
  const pgoff_t indirect_index_lv3 = indirect_index_lv2 + indirect_blks * 2;

  // Check invalid page offset exception case
  pgoff_t indirect_index_invalid_lv4 = indirect_index_lv3 + indirect_blks * kNidsPerBlock;
  {
    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, indirect_index_invalid_lv4, &dnode_page),
              ZX_ERR_NOT_FOUND);
  }

  // Check invalid address
  nid_t nid;
  {
    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, indirect_index_lv3 + 1, &dnode_page), ZX_OK);
    nid = dnode_page.GetPage<NodePage>().NidOfNode();
  }

  // fault injection for GetNodePage()
  fs().SyncFs();

  MapTester::SetCachedNatEntryBlockAddress(node_manager, nid, kNullAddr);

  {
    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, indirect_index_lv3, &dnode_page), ZX_ERR_NOT_FOUND);
  }

  // Check IncValidNodeCount() exception case
  block_t tmp_total_valid_block_count = superblock_info.GetValidBlockCount();
  superblock_info.SetValidBlockCount(superblock_info.GetTotalBlockCount());
  {
    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, indirect_index_lv1 + direct_blks, &dnode_page),
              ZX_ERR_NO_SPACE);
  }
  superblock_info.SetValidBlockCount(tmp_total_valid_block_count);

  block_t tmp_total_valid_node_count = superblock_info.GetValidNodeCount();
  superblock_info.SetValidNodeCount(superblock_info.GetMaxNodeCount());
  {
    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, indirect_index_lv1 + direct_blks, &dnode_page),
              ZX_ERR_NO_SPACE);
  }
  superblock_info.SetValidNodeCount(tmp_total_valid_node_count);

  // Check NewNodePage() exception case
  TestFile test_vnode = env_.CreateFileWithoutParent();
  ASSERT_TRUE(test_vnode);

  test_vnode->SetFlag(InodeInfoFlag::kNoAlloc);
  test_vnode->ClearDirty();
  ASSERT_EQ(test_vnode->NewInodePage().status_value(), ZX_ERR_ACCESS_DENIED);
  test_vnode->ClearFlag(InodeInfoFlag::kNoAlloc);

  tmp_total_valid_block_count = superblock_info.GetValidBlockCount();
  superblock_info.SetValidBlockCount(superblock_info.GetTotalBlockCount());
  ASSERT_EQ(test_vnode->NewInodePage().status_value(), ZX_ERR_NO_SPACE);
  test_vnode.Close();
  superblock_info.SetValidBlockCount(tmp_total_valid_block_count);

  vnode->SetBlockCount(0);

  // Check MaxNid
  const Superblock &sb_raw = superblock_info.GetSuperblock();
  uint32_t nat_segs = sb_raw.segment_count_nat / 2;
  uint32_t nat_blocks = nat_segs << sb_raw.log_blocks_per_seg;
  ASSERT_EQ(fs().GetNodeManager().GetMaxNid(), kNatEntryPerBlock * nat_blocks);
}

TEST_F(NodeManagerTest, TruncateDoubleIndirect) TA_NO_THREAD_SAFETY_ANALYSIS {
  // Alloc Inode
  TestFile vnode = env_.CreateFileWithoutParent();
  ASSERT_TRUE(vnode);
  ASSERT_TRUE(vnode->NewInodePage().is_ok());

  SuperblockInfo &superblock_info = fs().GetSuperblockInfo();

  // Inode block
  //   |- direct node
  //   |- direct node
  //   |- indirect node
  //   |            `- direct node
  //   |- indirect node
  //   |            `- direct node
  //   `- double indirect node
  //                `- indirect node
  //                      `- direct node

  // Alloc a double indirect node (level 3)
  const pgoff_t direct_blks = kAddrsPerBlock;
  const pgoff_t indirect_blks = static_cast<const pgoff_t>(kAddrsPerBlock) * kNidsPerBlock;
  const pgoff_t direct_index = kAddrsPerInode + 1;
  const pgoff_t indirect_index = direct_index + direct_blks * 2;
  const pgoff_t double_indirect_index = indirect_index + indirect_blks * 2;
  const uint32_t inode_cnt = 2;

  ASSERT_EQ(superblock_info.GetValidInodeCount(), inode_cnt);
  ASSERT_EQ(superblock_info.GetValidNodeCount(), inode_cnt);

  std::vector<nid_t> nids;
  NodeManager &node_manager = fs().GetNodeManager();
  uint64_t initial_free_nid_cnt = node_manager.GetFreeNidCount();

  // Alloc a direct node at double_indirect_index
  {
    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, double_indirect_index, &dnode_page), ZX_OK);
    nids.push_back(dnode_page.GetPage<NodePage>().NidOfNode());
  }

  // # of alloc nodes = 1 double indirect + 1 indirect + 1 direct
  uint32_t alloc_node_cnt = 3;
  uint32_t node_cnt = inode_cnt + alloc_node_cnt;

  // alloc_dnode cnt should be one
  ASSERT_EQ(nids.size(), 1UL);
  ASSERT_EQ(superblock_info.GetValidInodeCount(), inode_cnt);
  ASSERT_EQ(superblock_info.GetValidNodeCount(), node_cnt);

  // Truncate double the indirect node
  ASSERT_EQ(vnode->TruncateInodeBlocks(double_indirect_index), ZX_OK);
  node_cnt = inode_cnt;
  ASSERT_EQ(superblock_info.GetValidNodeCount(), node_cnt);

  MapTester::RemoveTruncatedNode(node_manager, nids);
  ASSERT_EQ(nids.size(), 0UL);

  ASSERT_EQ(node_manager.GetFreeNidCount(), initial_free_nid_cnt - alloc_node_cnt);
  fs().SyncFs();
  // After checkpoint, we can reuse the removed nodes
  ASSERT_EQ(node_manager.GetFreeNidCount(), initial_free_nid_cnt);
}

TEST_F(NodeManagerTest, TruncateIndirect) TA_NO_THREAD_SAFETY_ANALYSIS {
  // Alloc Inode
  TestFile vnode = env_.CreateFileWithoutParent();
  ASSERT_TRUE(vnode);
  ASSERT_TRUE(vnode->NewInodePage().is_ok());

  SuperblockInfo &superblock_info = fs().GetSuperblockInfo();

  // Inode block
  //   |- direct node
  //   |- direct node
  //   |- indirect node
  //   |            `- direct node
  // Fill indirect node (level 2)
  const pgoff_t direct_blks = kAddrsPerBlock;
  const pgoff_t direct_index = kAddrsPerInode + 1;
  const pgoff_t indirect_index = direct_index + direct_blks * 2;
  const uint32_t inode_cnt = 2;
  ASSERT_EQ(superblock_info.GetValidInodeCount(), inode_cnt);
  ASSERT_EQ(superblock_info.GetValidNodeCount(), inode_cnt);

  std::vector<nid_t> nids;
  NodeManager &node_manager = fs().GetNodeManager();
  uint64_t initial_free_nid_cnt = node_manager.GetFreeNidCount();

  // Start from kAddrsPerInode to alloc new dnodes
  for (pgoff_t i = kAddrsPerInode; i <= indirect_index; i += kAddrsPerBlock) {
    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, i, &dnode_page), ZX_OK);
    nids.push_back(dnode_page.GetPage<NodePage>().NidOfNode());
  }

  uint32_t indirect_node_cnt = 1;
  uint32_t direct_node_cnt = 3;
  uint32_t node_cnt = inode_cnt + direct_node_cnt + indirect_node_cnt;
  uint32_t alloc_node_cnt = indirect_node_cnt + direct_node_cnt;

  ASSERT_EQ(nids.size(), direct_node_cnt);
  ASSERT_EQ(superblock_info.GetValidInodeCount(), inode_cnt);
  ASSERT_EQ(superblock_info.GetValidNodeCount(), node_cnt);

  // Truncate indirect nodes
  ASSERT_EQ(vnode->TruncateInodeBlocks(indirect_index), ZX_OK);
  --indirect_node_cnt;
  --direct_node_cnt;
  node_cnt = inode_cnt + direct_node_cnt + indirect_node_cnt;
  ASSERT_EQ(superblock_info.GetValidNodeCount(), node_cnt);

  MapTester::RemoveTruncatedNode(node_manager, nids);

  ASSERT_EQ(nids.size(), direct_node_cnt);

  // Truncate direct nodes
  ASSERT_EQ(vnode->TruncateInodeBlocks(direct_index), ZX_OK);
  direct_node_cnt -= 2;
  node_cnt = inode_cnt + direct_node_cnt + indirect_node_cnt;
  ASSERT_EQ(superblock_info.GetValidNodeCount(), node_cnt);

  MapTester::RemoveTruncatedNode(node_manager, nids);
  ASSERT_EQ(nids.size(), direct_node_cnt);

  ASSERT_EQ(superblock_info.GetValidInodeCount(), inode_cnt);

  ASSERT_EQ(node_manager.GetFreeNidCount(), initial_free_nid_cnt - alloc_node_cnt);
  fs().SyncFs();
  // After checkpoint, we can reuse the removed nodes
  ASSERT_EQ(node_manager.GetFreeNidCount(), initial_free_nid_cnt);
}

TEST_F(NodeManagerTest, TruncateExceptionCase) TA_NO_THREAD_SAFETY_ANALYSIS {
  // Alloc Inode
  TestFile vnode = env_.CreateFileWithoutParent();
  ASSERT_TRUE(vnode);
  ASSERT_TRUE(vnode->NewInodePage().is_ok());

  SuperblockInfo &superblock_info = fs().GetSuperblockInfo();

  // Inode block
  //   |- direct node
  //   |- direct node

  // Fill direct node (level 1)
  const uint32_t inode_cnt = 2;

  ASSERT_EQ(superblock_info.GetValidInodeCount(), inode_cnt);
  ASSERT_EQ(superblock_info.GetValidNodeCount(), inode_cnt);

  const pgoff_t direct_index = 1;
  const pgoff_t direct_blks = kAddrsPerBlock;
  const pgoff_t indirect_blks = static_cast<const pgoff_t>(kAddrsPerBlock) * kNidsPerBlock;
  const pgoff_t indirect_index_lv1 = direct_index + kAddrsPerInode;
  const pgoff_t indirect_index_lv1_2nd = indirect_index_lv1 + direct_blks;
  const pgoff_t indirect_index_lv2 = indirect_index_lv1 + direct_blks * 2;
  const pgoff_t indirect_index_lv3 = indirect_index_lv2 + indirect_blks * 2;

  // Check invalid page offset exception case
  pgoff_t indirect_index_invalid_lv4 = indirect_index_lv3 + indirect_blks * kNidsPerBlock;

  std::vector<nid_t> nids;
  NodeManager &node_manager = fs().GetNodeManager();
  uint64_t initial_free_nid_cnt = node_manager.GetFreeNidCount();

  // Start from kAddrsPerInode to alloc new dnodes
  for (pgoff_t i = kAddrsPerInode; i <= indirect_index_lv3 + kNidsPerBlock; i += kAddrsPerBlock) {
    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, i, &dnode_page), ZX_OK);
    nids.push_back(dnode_page.GetPage<NodePage>().NidOfNode());
  }

  uint32_t direct_node_cnt = 4 + kNidsPerBlock * 2;
  uint32_t indirect_node_cnt = 4;  // 1 double indirect + 3 indirect
  uint32_t node_cnt = inode_cnt + direct_node_cnt + indirect_node_cnt;

  ASSERT_EQ(nids.size(), direct_node_cnt);
  ASSERT_EQ(superblock_info.GetValidInodeCount(), inode_cnt);
  ASSERT_EQ(superblock_info.GetValidNodeCount(), node_cnt);

  // 1. Truncate invalid node
  ASSERT_EQ(vnode->TruncateInodeBlocks(indirect_index_invalid_lv4), ZX_ERR_NOT_FOUND);

  block_t fault_addr = kNewAddr - 1;
  // 2. Check exception case of TruncatePartialNodes()
  FaultInjectToDnodeAndTruncate(node_manager, *vnode, indirect_index_lv3 + kNidsPerBlock,
                                fault_addr, ZX_ERR_OUT_OF_RANGE);
  FaultInjectToDnodeAndTruncate(node_manager, *vnode, indirect_index_lv2 + kNidsPerBlock,
                                fault_addr, ZX_ERR_OUT_OF_RANGE);
  --indirect_node_cnt;

  // 3. Check exception case of TruncateNodes()
  FaultInjectToDnodeAndTruncate(node_manager, *vnode, indirect_index_lv3, fault_addr,
                                ZX_ERR_OUT_OF_RANGE);
  FaultInjectToDnodeAndTruncate(node_manager, *vnode, indirect_index_lv2, fault_addr,
                                ZX_ERR_OUT_OF_RANGE);
  --indirect_node_cnt;

  // 4. Check exception case of TruncateDnode()
  FaultInjectToDnodeAndTruncate(node_manager, *vnode, indirect_index_lv1_2nd, fault_addr,
                                ZX_ERR_OUT_OF_RANGE);
  --indirect_node_cnt;

  // 5. Check exception case truncation of invalid address
  FaultInjectToDnodeAndTruncate(node_manager, *vnode, indirect_index_lv1, kNullAddr, ZX_OK);
  --indirect_node_cnt;
  node_cnt = inode_cnt + indirect_node_cnt;
  ASSERT_EQ(superblock_info.GetValidNodeCount(), node_cnt);

  // 6. Wrap up
  MapTester::RemoveTruncatedNode(node_manager, nids);
  ASSERT_EQ(nids.size(), 0UL);

  ASSERT_EQ(superblock_info.GetValidInodeCount(), inode_cnt);

  fs().SyncFs();

  // After checkpoint, we can reuse the removed nodes
  ASSERT_EQ(node_manager.GetFreeNidCount(), initial_free_nid_cnt);
}

TEST_F(NodeManagerTest, NodeFooter) TA_NO_THREAD_SAFETY_ANALYSIS {
  // Alloc Inode
  TestFile vnode = env_.CreateFileWithoutParent();
  ASSERT_TRUE(vnode);
  ASSERT_TRUE(vnode->NewInodePage().is_ok());
  nid_t inode_nid = vnode->Ino();

  {
    const pgoff_t direct_index = 1;
    LockedPage locked_dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, direct_index, &locked_dnode_page), ZX_OK);
    NodePage *dnode_page = &locked_dnode_page.GetPage<NodePage>();
    CheckDnodePage(*dnode_page, inode_nid);

    LockedPage locked_page;
    fs().GetNodeVnode().GrabLockedPage(direct_index, &locked_page);
    NodePage *page = &locked_page.GetPage<NodePage>();

    // Check CopyNodeFooterFrom()
    page->CopyNodeFooterFrom(*dnode_page);

    ASSERT_EQ(page->InoOfNode(), vnode->Ino());
    ASSERT_EQ(page->InoOfNode(), dnode_page->InoOfNode());
    ASSERT_EQ(page->NidOfNode(), dnode_page->NidOfNode());
    ASSERT_EQ(page->OfsOfNode(), dnode_page->OfsOfNode());
    ASSERT_EQ(page->CpverOfNode(), dnode_page->CpverOfNode());
    ASSERT_EQ(page->NextBlkaddrOfNode(), dnode_page->NextBlkaddrOfNode());

    // Check footer.flag
    ASSERT_EQ(page->IsFsyncDnode(), dnode_page->IsFsyncDnode());
    ASSERT_EQ(page->IsFsyncDnode(), false);
    page->SetFsyncMark(true);
    ASSERT_EQ(page->IsFsyncDnode(), true);
    page->SetFsyncMark(false);
    ASSERT_EQ(page->IsFsyncDnode(), false);

    ASSERT_EQ(page->IsDentDnode(), dnode_page->IsDentDnode());
    ASSERT_EQ(page->IsDentDnode(), false);
    page->SetDentryMark(false);
    ASSERT_EQ(page->IsDentDnode(), false);
    page->SetDentryMark(true);
    ASSERT_EQ(page->IsDentDnode(), true);
    bool mark = !fs().GetNodeManager().IsCheckpointedNode(page->InoOfNode());
    page->SetDentryMark(mark);
    ASSERT_EQ(page->IsDentDnode(), true);

    MapTester::SetCachedNatEntryCheckpointed(fs().GetNodeManager(), dnode_page->NidOfNode());
    mark = !fs().GetNodeManager().IsCheckpointedNode(page->InoOfNode());
    page->SetDentryMark(mark);
    ASSERT_EQ(page->IsDentDnode(), false);
  }
}

TEST_F(NodeManagerTest, GetDataBlockAddressesSinglePage) TA_NO_THREAD_SAFETY_ANALYSIS {
  // Alloc inode
  TestFile vnode = env_.CreateFileWithoutParent();
  ASSERT_TRUE(vnode);
  ASSERT_TRUE(vnode->NewInodePage().is_ok());

  NodeManager &node_manager = fs().GetNodeManager();
  uint64_t free_node_cnt = node_manager.GetFreeNidCount();
  uint8_t buf[kBlockSize] = {1};
  size_t out_actual;

  // Inode block
  //   |- direct node
  //   |- direct node
  //   |- indirect node
  //   |            `- direct node
  //   |- indirect node
  //   |            `- direct node
  //   `- double indirect node
  //                `- indirect node
  //                      `- direct node

  // Check inode (level 0)
  const pgoff_t direct_index = 0;
  pgoff_t file_offset = direct_index * kBlockSize;
  {
    vnode->Truncate(file_offset);
    ASSERT_EQ(vnode.Write(buf, sizeof(buf), direct_index, &out_actual), ZX_OK);
    ASSERT_EQ(vnode->SyncFile(false), ZX_OK);

    auto block_addresses_or = vnode->GetAddresses(direct_index, 1);
    ASSERT_TRUE(block_addresses_or.is_ok());
    auto block_addresses = block_addresses_or.value();
    ASSERT_EQ(node_manager.GetFreeNidCount(), free_node_cnt);

    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, direct_index, &dnode_page), ZX_OK);
    ASSERT_EQ(dnode_page.GetPage<NodePage>().GetBlockAddr(0ULL), block_addresses.front());
  }

  // Check direct node (level 1)
  const pgoff_t indirect_index_lv1 = direct_index + kAddrsPerInode;
  file_offset = indirect_index_lv1 * kBlockSize;
  {
    vnode->Truncate(file_offset);
    ASSERT_EQ(vnode.Write(buf, sizeof(buf), file_offset, &out_actual), ZX_OK);
    ASSERT_EQ(vnode->SyncFile(false), ZX_OK);

    auto block_addresses_or = vnode->GetAddresses(indirect_index_lv1, 1);
    ASSERT_TRUE(block_addresses_or.is_ok());
    auto block_addresses = block_addresses_or.value();
    ASSERT_EQ(node_manager.GetFreeNidCount(), free_node_cnt -= 1);

    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, indirect_index_lv1, &dnode_page), ZX_OK);
    ASSERT_EQ(dnode_page.GetPage<NodePage>().GetBlockAddr(0ULL), block_addresses.front());
  }

  // Check indirect node (level 2)
  const pgoff_t direct_blks = kAddrsPerBlock;
  const pgoff_t indirect_index_lv2 = indirect_index_lv1 + direct_blks * 2;
  file_offset = indirect_index_lv2 * kBlockSize;
  {
    vnode->Truncate(file_offset);
    ASSERT_EQ(vnode.Write(buf, sizeof(buf), file_offset, &out_actual), ZX_OK);
    ASSERT_EQ(vnode->SyncFile(false), ZX_OK);

    auto block_addresses_or = vnode->GetAddresses(indirect_index_lv2, 1);
    ASSERT_TRUE(block_addresses_or.is_ok());
    auto block_addresses = block_addresses_or.value();
    ASSERT_EQ(node_manager.GetFreeNidCount(), free_node_cnt -= 2);

    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, indirect_index_lv2, &dnode_page), ZX_OK);
    ASSERT_EQ(dnode_page.GetPage<NodePage>().GetBlockAddr(0ULL), block_addresses.front());
  }

  // Check second indirect node (level 2)
  const pgoff_t indirect_blks = static_cast<const pgoff_t>(kAddrsPerBlock) * kNidsPerBlock;
  file_offset = (indirect_index_lv2 + indirect_blks) * kBlockSize;
  {
    vnode->Truncate(file_offset);
    ASSERT_EQ(vnode.Write(buf, sizeof(buf), file_offset, &out_actual), ZX_OK);
    ASSERT_EQ(vnode->SyncFile(false), ZX_OK);

    auto block_addresses_or = vnode->GetAddresses(indirect_index_lv2 + indirect_blks, 1);
    ASSERT_TRUE(block_addresses_or.is_ok());
    auto block_addresses = block_addresses_or.value();
    ASSERT_EQ(node_manager.GetFreeNidCount(), free_node_cnt -= 2);

    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, indirect_index_lv2 + indirect_blks, &dnode_page), ZX_OK);
    ASSERT_EQ(dnode_page.GetPage<NodePage>().GetBlockAddr(0ULL), block_addresses.front());
  }

  // Check double indirect node (level 3)
  pgoff_t indirect_index_lv3 = indirect_index_lv2 + indirect_blks * 2;
  file_offset = indirect_index_lv3 * kBlockSize;
  {
    vnode->Truncate(file_offset);
    ASSERT_EQ(vnode.Write(buf, sizeof(buf), file_offset, &out_actual), ZX_OK);
    ASSERT_EQ(vnode->SyncFile(false), ZX_OK);

    auto block_addresses_or = vnode->GetAddresses(indirect_index_lv3, 1);
    ASSERT_TRUE(block_addresses_or.is_ok());
    auto block_addresses = block_addresses_or.value();
    ASSERT_EQ(node_manager.GetFreeNidCount(), free_node_cnt -= 3);

    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, indirect_index_lv3, &dnode_page), ZX_OK);
    ASSERT_EQ(dnode_page.GetPage<NodePage>().GetBlockAddr(0ULL), block_addresses.front());
  }

  vnode->SetBlockCount(0);
}

TEST_F(NodeManagerTest, GetDataBlockAddressesMultiPage) TA_NO_THREAD_SAFETY_ANALYSIS {
  // Alloc inode
  TestFile vnode = env_.CreateFileWithoutParent();
  ASSERT_TRUE(vnode);
  ASSERT_TRUE(vnode->NewInodePage().is_ok());

  NodeManager &node_manager = fs().GetNodeManager();
  uint64_t free_node_cnt = node_manager.GetFreeNidCount();
  uint8_t buf[kBlockSize * 2] = {1};
  size_t out_actual;

  // Inode block
  //   |- direct node
  //   |- direct node
  //   |- indirect node
  //   |            `- direct node
  //   |- indirect node
  //   |            `- direct node
  //   `- double indirect node
  //                `- indirect node
  //                      `- direct node

  // Check inode (level 0)
  const pgoff_t direct_index = 0;
  pgoff_t file_offset = direct_index * kBlockSize;
  {
    vnode->Truncate(file_offset);
    ASSERT_EQ(vnode.Write(buf, sizeof(buf), file_offset, &out_actual), ZX_OK);
    ASSERT_EQ(vnode->SyncFile(false), ZX_OK);

    auto block_addresses_or = vnode->GetAddresses(direct_index, 2);
    ASSERT_TRUE(block_addresses_or.is_ok());
    auto block_addresses = block_addresses_or.value();
    ASSERT_EQ(block_addresses.size(), 2u);
    ASSERT_EQ(node_manager.GetFreeNidCount(), free_node_cnt);  // inode dnode

    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, direct_index, &dnode_page), ZX_OK);

    ASSERT_EQ(dnode_page.GetPage<NodePage>().GetBlockAddr(0ULL), block_addresses[0]);
    ASSERT_EQ(dnode_page.GetPage<NodePage>().GetBlockAddr(1ULL), block_addresses[1]);
  }

  // Check direct node (level 1)
  const pgoff_t indirect_index_lv1 = direct_index + kAddrsPerInode;
  file_offset = indirect_index_lv1 * kBlockSize;
  {
    vnode->Truncate(file_offset);
    ASSERT_EQ(vnode.Write(buf, sizeof(buf), file_offset, &out_actual), ZX_OK);
    ASSERT_EQ(vnode->SyncFile(false), ZX_OK);

    auto block_addresses_or = vnode->GetAddresses(indirect_index_lv1, 2);
    ASSERT_TRUE(block_addresses_or.is_ok());
    auto block_addresses = block_addresses_or.value();
    ASSERT_EQ(block_addresses.size(), 2u);
    ASSERT_EQ(node_manager.GetFreeNidCount(), free_node_cnt -= 1);  // direct node

    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, indirect_index_lv1, &dnode_page), ZX_OK);

    ASSERT_EQ(dnode_page.GetPage<NodePage>().GetBlockAddr(0ULL), block_addresses[0]);
    ASSERT_EQ(dnode_page.GetPage<NodePage>().GetBlockAddr(1ULL), block_addresses[1]);
  }

  // Check indirect node (level 2)
  const pgoff_t direct_blks = kAddrsPerBlock;
  const pgoff_t indirect_index_lv2 = indirect_index_lv1 + direct_blks * 2;
  file_offset = indirect_index_lv2 * kBlockSize;
  {
    vnode->Truncate(file_offset);
    ASSERT_EQ(vnode.Write(buf, sizeof(buf), file_offset, &out_actual), ZX_OK);
    ASSERT_EQ(vnode->SyncFile(false), ZX_OK);

    auto block_addresses_or = vnode->GetAddresses(indirect_index_lv2, 2);
    ASSERT_TRUE(block_addresses_or.is_ok());
    auto block_addresses = block_addresses_or.value();
    ASSERT_EQ(block_addresses.size(), 2u);
    ASSERT_EQ(node_manager.GetFreeNidCount(), free_node_cnt -= 2);  // indirect + direct node

    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, indirect_index_lv2, &dnode_page), ZX_OK);

    ASSERT_EQ(dnode_page.GetPage<NodePage>().GetBlockAddr(0ULL), block_addresses[0]);
    ASSERT_EQ(dnode_page.GetPage<NodePage>().GetBlockAddr(1ULL), block_addresses[1]);
  }

  // Check second indirect node (level 2)
  const pgoff_t indirect_blks = static_cast<const pgoff_t>(kAddrsPerBlock) * kNidsPerBlock;
  file_offset = (indirect_index_lv2 + indirect_blks) * kBlockSize;
  {
    vnode->Truncate(file_offset);
    ASSERT_EQ(vnode.Write(buf, sizeof(buf), file_offset, &out_actual), ZX_OK);
    ASSERT_EQ(vnode->SyncFile(false), ZX_OK);

    auto block_addresses_or = vnode->GetAddresses(indirect_index_lv2 + indirect_blks, 2);
    ASSERT_TRUE(block_addresses_or.is_ok());
    auto block_addresses = block_addresses_or.value();
    ASSERT_EQ(block_addresses.size(), 2u);
    ASSERT_EQ(node_manager.GetFreeNidCount(), free_node_cnt -= 2);  // indirect + direct node

    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, indirect_index_lv2 + indirect_blks, &dnode_page), ZX_OK);

    ASSERT_EQ(dnode_page.GetPage<NodePage>().GetBlockAddr(0ULL), block_addresses[0]);
    ASSERT_EQ(dnode_page.GetPage<NodePage>().GetBlockAddr(1ULL), block_addresses[1]);
  }

  // Check double indirect node (level 3)
  pgoff_t indirect_index_lv3 = indirect_index_lv2 + indirect_blks * 2;
  file_offset = indirect_index_lv3 * kBlockSize;
  {
    vnode->Truncate(file_offset);
    ASSERT_EQ(vnode.Write(buf, sizeof(buf), file_offset, &out_actual), ZX_OK);
    ASSERT_EQ(vnode->SyncFile(false), ZX_OK);

    auto block_addresses_or = vnode->GetAddresses(indirect_index_lv3, 2);
    ASSERT_TRUE(block_addresses_or.is_ok());
    auto block_addresses = block_addresses_or.value();
    ASSERT_EQ(block_addresses.size(), 2u);
    ASSERT_EQ(node_manager.GetFreeNidCount(),
              free_node_cnt -= 3);  // double indirect + indirect + direct dnode

    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, indirect_index_lv3, &dnode_page), ZX_OK);

    ASSERT_EQ(dnode_page.GetPage<NodePage>().GetBlockAddr(0ULL), block_addresses[0]);
    ASSERT_EQ(dnode_page.GetPage<NodePage>().GetBlockAddr(1ULL), block_addresses[1]);
  }

  vnode->SetBlockCount(0);
}

TEST_F(NodeManagerTest, GetDataBlockAddressesCrossMultiPage) TA_NO_THREAD_SAFETY_ANALYSIS {
  // Alloc inode
  TestFile vnode = env_.CreateFileWithoutParent();
  ASSERT_TRUE(vnode);
  ASSERT_TRUE(vnode->NewInodePage().is_ok());

  NodeManager &node_manager = fs().GetNodeManager();
  uint64_t free_node_cnt = node_manager.GetFreeNidCount();
  uint8_t buf[kBlockSize * 2] = {1};
  size_t out_actual;

  // Inode block
  //   |- direct node
  //   |- direct node
  //   |- indirect node
  //   |            `- direct node
  //   |- indirect node
  //   |            `- direct node
  //   `- double indirect node
  //                `- indirect node
  //                      `- direct node

  // Check inode + direct node (level 0 ~ 1)
  pgoff_t file_offset = static_cast<pgoff_t>((kAddrsPerInode - 1)) * kBlockSize;
  {
    vnode->Truncate(file_offset);
    ASSERT_EQ(vnode.Write(buf, sizeof(buf), file_offset, &out_actual), ZX_OK);
    ASSERT_EQ(vnode->SyncFile(false), ZX_OK);

    auto block_addresses_or = vnode->GetAddresses(kAddrsPerInode - 1, 2);
    ASSERT_TRUE(block_addresses_or.is_ok());
    auto block_addresses = block_addresses_or.value();
    ASSERT_EQ(block_addresses.size(), 2u);
    ASSERT_EQ(node_manager.GetFreeNidCount(), free_node_cnt -= 1);  // direct node

    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, kAddrsPerInode - 1, &dnode_page), ZX_OK);
    ASSERT_EQ(dnode_page.GetPage<NodePage>().GetBlockAddr(kAddrsPerInode - 1), block_addresses[0]);
    dnode_page.reset();

    ASSERT_EQ(GetLockedDnodePage(*vnode, kAddrsPerInode, &dnode_page), ZX_OK);
    ASSERT_EQ(dnode_page.GetPage<NodePage>().GetBlockAddr(0ULL), block_addresses[1]);
  }

  // Check direct node + direct node (level 1)
  const pgoff_t direct_blks = kAddrsPerBlock;
  const pgoff_t indirect_index_lv1 = kAddrsPerInode;
  file_offset = (indirect_index_lv1 + direct_blks - 1) * kBlockSize;
  {
    vnode->Truncate(file_offset);
    ASSERT_EQ(vnode.Write(buf, sizeof(buf), file_offset, &out_actual), ZX_OK);
    ASSERT_EQ(vnode->SyncFile(false), ZX_OK);

    auto block_addresses_or = vnode->GetAddresses(indirect_index_lv1 + direct_blks - 1, 2);
    ASSERT_TRUE(block_addresses_or.is_ok());
    auto block_addresses = block_addresses_or.value();
    ASSERT_EQ(block_addresses.size(), 2u);
    ASSERT_EQ(node_manager.GetFreeNidCount(), free_node_cnt -= 1);  // direct dnode

    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, indirect_index_lv1 + direct_blks - 1, &dnode_page), ZX_OK);
    ASSERT_EQ(dnode_page.GetPage<NodePage>().GetBlockAddr(kAddrsPerBlock - 1), block_addresses[0]);
    dnode_page.reset();

    ASSERT_EQ(GetLockedDnodePage(*vnode, indirect_index_lv1 + direct_blks, &dnode_page), ZX_OK);
    ASSERT_EQ(dnode_page.GetPage<NodePage>().GetBlockAddr(0ULL), block_addresses[1]);
  }

  // Check direct node + indirect node (level 1 ~ 2)
  file_offset = (indirect_index_lv1 + direct_blks * 2 - 1) * kBlockSize;
  {
    vnode->Truncate(file_offset);
    ASSERT_EQ(vnode.Write(buf, sizeof(buf), file_offset, &out_actual), ZX_OK);
    ASSERT_EQ(vnode->SyncFile(false), ZX_OK);

    auto block_addresses_or = vnode->GetAddresses(indirect_index_lv1 + direct_blks * 2 - 1, 2);
    ASSERT_TRUE(block_addresses_or.is_ok());
    auto block_addresses = block_addresses_or.value();
    ASSERT_EQ(block_addresses.size(), 2u);
    ASSERT_EQ(node_manager.GetFreeNidCount(), free_node_cnt -= 2);  // indirect + direct node

    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, indirect_index_lv1 + direct_blks * 2 - 1, &dnode_page),
              ZX_OK);
    ASSERT_EQ(dnode_page.GetPage<NodePage>().GetBlockAddr(kAddrsPerBlock - 1), block_addresses[0]);
    dnode_page.reset();

    ASSERT_EQ(GetLockedDnodePage(*vnode, indirect_index_lv1 + direct_blks * 2, &dnode_page), ZX_OK);
    ASSERT_EQ(dnode_page.GetPage<NodePage>().GetBlockAddr(0ULL), block_addresses[1]);
  }

  // Check indirect node (level 2)
  const pgoff_t indirect_index_lv2 = indirect_index_lv1 + direct_blks * kAddrsPerBlock;
  file_offset = (indirect_index_lv2 - 1) * kBlockSize;
  {
    vnode->Truncate(file_offset);
    ASSERT_EQ(vnode.Write(buf, sizeof(buf), file_offset, &out_actual), ZX_OK);
    ASSERT_EQ(vnode->SyncFile(false), ZX_OK);

    auto block_addresses_or = vnode->GetAddresses(indirect_index_lv2 - 1, 2);
    ASSERT_TRUE(block_addresses_or.is_ok());
    auto block_addresses = block_addresses_or.value();
    ASSERT_EQ(block_addresses.size(), 2u);
    ASSERT_EQ(node_manager.GetFreeNidCount(), free_node_cnt -= 2);  //  direct node

    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, indirect_index_lv2 - 1, &dnode_page), ZX_OK);
    ASSERT_EQ(dnode_page.GetPage<NodePage>().GetBlockAddr(kAddrsPerBlock - 1), block_addresses[0]);
    dnode_page.reset();

    ASSERT_EQ(GetLockedDnodePage(*vnode, indirect_index_lv2, &dnode_page), ZX_OK);
    ASSERT_EQ(dnode_page.GetPage<NodePage>().GetBlockAddr(0ULL), block_addresses[1]);
  }

  // Check second indirect node (level 3)
  const pgoff_t indirect_blks = static_cast<const pgoff_t>(kAddrsPerBlock) * kNidsPerBlock;
  file_offset = (indirect_index_lv2 + indirect_blks + direct_blks - 1) * kBlockSize;
  {
    vnode->Truncate(file_offset);
    ASSERT_EQ(vnode.Write(buf, sizeof(buf), file_offset, &out_actual), ZX_OK);
    ASSERT_EQ(vnode->SyncFile(false), ZX_OK);

    auto block_addresses_or =
        vnode->GetAddresses(indirect_index_lv2 + indirect_blks + direct_blks - 1, 2);
    ASSERT_TRUE(block_addresses_or.is_ok());
    auto block_addresses = block_addresses_or.value();
    ASSERT_EQ(block_addresses.size(), 2u);
    ASSERT_EQ(node_manager.GetFreeNidCount(),
              free_node_cnt -= 3);  // direct node + indirect + direct node

    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, indirect_index_lv2 + indirect_blks + direct_blks - 1,
                                 &dnode_page),
              ZX_OK);
    ASSERT_EQ(dnode_page.GetPage<NodePage>().GetBlockAddr(kAddrsPerBlock - 1), block_addresses[0]);
    dnode_page.reset();

    ASSERT_EQ(
        GetLockedDnodePage(*vnode, indirect_index_lv2 + indirect_blks + direct_blks, &dnode_page),
        ZX_OK);
    ASSERT_EQ(dnode_page.GetPage<NodePage>().GetBlockAddr(0ULL), block_addresses[1]);
  }

  // Check double indirect node (level 2 ~ 3)
  pgoff_t indirect_index_lv3 = indirect_index_lv2 + indirect_blks * 2;
  file_offset = (indirect_index_lv3 + direct_blks - 1) * kBlockSize;
  {
    vnode->Truncate(file_offset);
    ASSERT_EQ(vnode.Write(buf, sizeof(buf), file_offset, &out_actual), ZX_OK);
    ASSERT_EQ(vnode->SyncFile(false), ZX_OK);

    auto block_addresses_or = vnode->GetAddresses(indirect_index_lv3 + direct_blks - 1, 2);
    ASSERT_TRUE(block_addresses_or.is_ok());
    auto block_addresses = block_addresses_or.value();
    ASSERT_EQ(block_addresses.size(), 2u);
    ASSERT_EQ(node_manager.GetFreeNidCount(),
              free_node_cnt -= 4);  // direct node + double indirect + indirect + direct node

    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, indirect_index_lv3 + direct_blks - 1, &dnode_page), ZX_OK);
    ASSERT_EQ(dnode_page.GetPage<NodePage>().GetBlockAddr(kAddrsPerBlock - 1), block_addresses[0]);
    dnode_page.reset();

    ASSERT_EQ(GetLockedDnodePage(*vnode, indirect_index_lv3 + direct_blks, &dnode_page), ZX_OK);
    ASSERT_EQ(dnode_page.GetPage<NodePage>().GetBlockAddr(0ULL), block_addresses[1]);
  }

  vnode->SetBlockCount(0);
}

TEST_F(NodeManagerTest, DnodeBidxConsistency) {
  // To test |StartBidxOfNode|, kTargetOffset must be bigger than kAddrsPerInode, which is 923.
  constexpr pgoff_t kTargetOffset = 30000U;
  TestFile vn = root().CreateFile("test");
  ASSERT_TRUE(vn);

  auto path_or = vn->GetNodePath(kTargetOffset);
  ASSERT_TRUE(path_or.is_ok());
  auto ofs_in_node_or = GetOfsInDnode(*path_or);

  size_t start_bidx_of_node;
  {
    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vn, kTargetOffset, &dnode_page), ZX_OK);
    start_bidx_of_node = dnode_page.GetPage<NodePage>().StartBidxOfNode(vn->GetAddrsPerInode());
  }
  ASSERT_EQ(start_bidx_of_node + ofs_in_node_or, kTargetOffset);
}

TEST_F(NodeManagerTest, MalformedNodeTree) TA_NO_THREAD_SAFETY_ANALYSIS {
  TestFile vnode = env_.CreateFileWithoutParent();
  ASSERT_TRUE(vnode);
  ASSERT_TRUE(vnode->NewInodePage().is_ok());

  TestFile vnode2 = env_.CreateFileWithoutParent();
  ASSERT_TRUE(vnode2);
  ASSERT_TRUE(vnode2->NewInodePage().is_ok());

  const pgoff_t direct_index = kAddrsPerInode;
  LockedPage dnode_page;
  ASSERT_EQ(GetLockedDnodePage(*vnode, direct_index, &dnode_page), ZX_OK);

  // Corrupt the inode's first direct node pointer (kNodeDir1Block) to point to the other inode NID
  // instead of the direct node NID.
  {
    LockedPage ipage;
    ASSERT_EQ(fs().GetNodeManager().GetNodePage(vnode->Ino(), &ipage), ZX_OK);
    ipage.WaitOnWriteback();
    ipage.GetPage<NodePage>().SetNid(kNodeDir1Block, vnode2->Ino());
    ipage.SetDirty();
  }

  // Attempting to find or get the direct node page should fail with ZX_ERR_NOT_FOUND
  // because the node at level 1 is an Inode, not a direct node.
  auto path_or = vnode->GetNodePath(direct_index);
  ASSERT_TRUE(path_or.is_ok());
  ASSERT_EQ(fs().GetNodeManager().FindLockedDnodePage(*path_or).status_value(), ZX_ERR_NOT_FOUND);
  ASSERT_EQ(fs().GetNodeManager().GetLockedDnodePage(*path_or, false).status_value(),
            ZX_ERR_NOT_FOUND);

  // Attempting to truncate should safely succeed by treating the invalid node as already removed,
  // without out-of-bounds memory access.
  ASSERT_EQ(vnode->TruncateInodeBlocks(direct_index), ZX_OK);
}

TEST_F(NodeManagerTest, MalformedNodeTreeRootIsNotInode) TA_NO_THREAD_SAFETY_ANALYSIS {
  TestFile vnode = env_.CreateFileWithoutParent();
  ASSERT_TRUE(vnode);
  ASSERT_TRUE(vnode->NewInodePage().is_ok());

  Level2Tree tree;
  ASSERT_NO_FATAL_FAILURE(BuildLevel2Tree(*vnode, &tree));

  // Make a level-1 path that starts from the IndirectNode and ends at its DirectNode. Both are
  // real nodes of |vnode|, and the leaf of the path is a DirectNode. Attempting to find or get
  // the direct node page should fail with ZX_ERR_NOT_FOUND only because the root of the path is
  // not an Inode.
  NodePath path = tree.path;
  path.ino = tree.indirect_nid;
  path.depth = 1;
  path.offset_in_node[0] = tree.path.offset_in_node[1];
  path.node_offset[1] = tree.path.node_offset[2];
  ASSERT_EQ(fs().GetNodeManager().FindLockedDnodePage(path).status_value(), ZX_ERR_NOT_FOUND);
  ASSERT_EQ(fs().GetNodeManager().GetLockedDnodePage(path, false).status_value(), ZX_ERR_NOT_FOUND);

  ASSERT_EQ(vnode->TruncateInodeBlocks(kLevel2Index), ZX_OK);
  vnode->SetBlockCount(0);
  fs().SyncFs();
}

TEST_F(NodeManagerTest, MalformedNodeTreeAtIndirectLevel) TA_NO_THREAD_SAFETY_ANALYSIS {
  // The intermediate-node type check in Find/GetLockedDnodePage (the
  // `i < level - 1 && IsDnode()` clause: an intermediate node must be an IndirectNode,
  // not a DirectNode) fires only at depth >= 2, so a level-1 path does not reach it.
  // This test builds a level-2 (single-indirect) path and points the intermediate slot
  // at a *real* DirectNode, so dropping that clause in production makes these
  // assertions fail.
  TestFile vnode = env_.CreateFileWithoutParent();
  ASSERT_TRUE(vnode);
  ASSERT_TRUE(vnode->NewInodePage().is_ok());

  Level2Tree tree;
  ASSERT_NO_FATAL_FAILURE(BuildLevel2Tree(*vnode, &tree));

  // Corrupt the intermediate slot (kNodeInd1Block) to point at the DirectNode instead
  // of the IndirectNode: the node at level < depth-1 is now a Dnode. (direct_nid is a
  // real leaf of this same tree, so no cycle is introduced.)
  {
    LockedPage ipage;
    ASSERT_EQ(fs().GetNodeManager().GetNodePage(vnode->Ino(), &ipage), ZX_OK);
    ipage.WaitOnWriteback();
    ipage.GetPage<NodePage>().SetNid(kNodeInd1Block, tree.direct_nid);
    ipage.SetDirty();
  }

  ASSERT_EQ(fs().GetNodeManager().FindLockedDnodePage(tree.path).status_value(), ZX_ERR_NOT_FOUND);
  ASSERT_EQ(fs().GetNodeManager().GetLockedDnodePage(tree.path, false).status_value(),
            ZX_ERR_NOT_FOUND);

  // Restore the intermediate pointer so the tree is well-formed for truncation/teardown.
  {
    LockedPage ipage;
    ASSERT_EQ(fs().GetNodeManager().GetNodePage(vnode->Ino(), &ipage), ZX_OK);
    ipage.WaitOnWriteback();
    ipage.GetPage<NodePage>().SetNid(kNodeInd1Block, tree.indirect_nid);
    ipage.SetDirty();
  }

  ASSERT_EQ(vnode->TruncateInodeBlocks(kLevel2Index), ZX_OK);
  vnode->SetBlockCount(0);
  fs().SyncFs();
}

TEST_F(NodeManagerTest, MalformedNodeTreeLeafIsIndirect) TA_NO_THREAD_SAFETY_ANALYSIS {
  // Complements MalformedNodeTreeAtIndirectLevel by exercising the leaf clause
  // `i == level - 1 && !IsDnode()` (a leaf of the path must be a DirectNode). The
  // wrong-typed node here is *another file's* IndirectNode, so no cycle/self-reference
  // is introduced -- pointing the leaf at its own parent would instead deadlock on
  // NodePage re-lock, which is a separate defect not under test here.
  TestFile vnode = env_.CreateFileWithoutParent();
  ASSERT_TRUE(vnode);
  ASSERT_TRUE(vnode->NewInodePage().is_ok());

  TestFile vnode2 = env_.CreateFileWithoutParent();
  ASSERT_TRUE(vnode2);
  ASSERT_TRUE(vnode2->NewInodePage().is_ok());

  Level2Tree tree, foreign;
  ASSERT_NO_FATAL_FAILURE(BuildLevel2Tree(*vnode, &tree));
  ASSERT_NO_FATAL_FAILURE(BuildLevel2Tree(*vnode2, &foreign));
  ASSERT_NE(foreign.indirect_nid, tree.indirect_nid);

  // Corrupt the leaf slot to point at another file's IndirectNode where a DirectNode is
  // expected: the node at level == depth - 1 is now a non-Dnode. (BuildLevel2Tree has
  // already verified foreign.indirect_nid is an IndirectNode.)
  {
    LockedPage ind_page;
    ASSERT_EQ(fs().GetNodeManager().GetNodePage(tree.indirect_nid, &ind_page), ZX_OK);
    ind_page.WaitOnWriteback();
    ind_page.GetPage<NodePage>().SetNid(tree.path.offset_in_node[1], foreign.indirect_nid);
    ind_page.SetDirty();
  }

  ASSERT_EQ(fs().GetNodeManager().FindLockedDnodePage(tree.path).status_value(), ZX_ERR_NOT_FOUND);
  ASSERT_EQ(fs().GetNodeManager().GetLockedDnodePage(tree.path, false).status_value(),
            ZX_ERR_NOT_FOUND);

  // Restore the leaf pointer so both trees are well-formed for teardown.
  {
    LockedPage ind_page;
    ASSERT_EQ(fs().GetNodeManager().GetNodePage(tree.indirect_nid, &ind_page), ZX_OK);
    ind_page.WaitOnWriteback();
    ind_page.GetPage<NodePage>().SetNid(tree.path.offset_in_node[1], tree.direct_nid);
    ind_page.SetDirty();
  }

  ASSERT_EQ(vnode->TruncateInodeBlocks(kLevel2Index), ZX_OK);
  vnode->SetBlockCount(0);
  ASSERT_EQ(vnode2->TruncateInodeBlocks(kLevel2Index), ZX_OK);
  vnode2->SetBlockCount(0);
  fs().SyncFs();
}

TEST_F(NodeManagerTest, DnodeCacheKeyedOnRequestedOffset) TA_NO_THREAD_SAFETY_ANALYSIS {
  // FindAddresses() reuses the dnode it holds while consecutive indices resolve to the same
  // node, skipping the traversal and its node-type checks. Both sides of that comparison
  // must come from NodePath: keyed on the page's on-disk OfsOfNode() instead, a forged
  // footer collides with a deeper level's offset, and the inode page returned by the
  // depth-0 lookup gets reused where the level-1 direct node belongs.
  TestFile vnode = env_.CreateFileWithoutParent();
  ASSERT_TRUE(vnode);
  ASSERT_TRUE(vnode->NewInodePage().is_ok());

  // Index 0 lives in the inode's i_addr[]. kLevel1Index lives in the first direct node at
  // in-node offset kAddrsPerInode, which is one past the end of i_addr[] -- i.e. i_nid[0].
  constexpr pgoff_t kLevel1Index = static_cast<pgoff_t>(kAddrsPerInode) * 2;
  const std::vector<pgoff_t> indices = {0, kLevel1Index};

  zx::result allocated = vnode->GetAddresses(indices);
  ASSERT_TRUE(allocated.is_ok());
  const block_t level1_addr = (*allocated)[1];

  block_t forged_reuse_result;
  {
    LockedPage ipage;
    ASSERT_EQ(fs().GetNodeManager().GetNodePage(vnode->Ino(), &ipage), ZX_OK);
    // What a forged reuse would read instead of level1_addr.
    forged_reuse_result = ipage.GetPage<NodePage>().GetNid(kNodeDir1Block);

    // Claim the first direct node's offset, so a cache keyed on the on-disk value would
    // report this inode as the node the level-1 path expects.
    ipage.WaitOnWriteback();
    ipage->GetAddress<Node>()->footer.flag =
        (uint32_t{1} << static_cast<uint32_t>(std::to_underlying(BitShift::kOffsetBitShift)));
    ipage.SetDirty();
    ASSERT_EQ(ipage.GetPage<NodePage>().OfsOfNode(), uint32_t{1});
    ASSERT_TRUE(ipage.GetPage<NodePage>().IsInode());
  }
  ASSERT_NE(forged_reuse_result, level1_addr);

  // Both indices in one request, so index 0 seeds the reuse state for kLevel1Index.
  zx::result found = vnode->FindAddresses(indices);
  ASSERT_TRUE(found.is_ok());
  EXPECT_EQ((*found)[1], level1_addr);
  EXPECT_NE((*found)[1], forged_reuse_result);
}

TEST_F(NodeManagerTest, NodeFooterMustMatchHowTheNodeWasFound) TA_NO_THREAD_SAFETY_ANALYSIS {
  // NodePage reads a block through its footer: IsInode() compares the recorded nid and ino,
  // and the accessors pick which arm of the union to use from that answer. A block whose
  // footer disagrees with the NAT entry it was found through therefore describes a layout
  // that is not its own, so it must not reach any of that.
  TestFile vnode = env_.CreateFileWithoutParent();
  ASSERT_TRUE(vnode);
  ASSERT_TRUE(vnode->NewInodePage().is_ok());

  constexpr pgoff_t kLevel1Index = kAddrsPerInode;
  zx::result allocated = vnode->GetAddresses({0, kLevel1Index});
  ASSERT_TRUE(allocated.is_ok());

  NodeManager &node_manager = fs().GetNodeManager();
  const nid_t ino = vnode->Ino();

  // A footer naming a different node than the one that was asked for.
  {
    LockedPage ipage;
    ASSERT_EQ(node_manager.GetNodePage(ino, &ipage), ZX_OK);
    ipage.WaitOnWriteback();
    ipage->GetAddress<Node>()->footer.nid = ino + 1;
    ipage.SetDirty();
  }
  {
    LockedPage ipage;
    EXPECT_EQ(node_manager.GetNodePage(ino, &ipage), ZX_ERR_IO_DATA_INTEGRITY);
  }

  // A footer naming an owner the NAT entry does not agree with.
  {
    LockedPage ipage;
    ASSERT_EQ(fs().GetNodeVnode().GrabLockedPage(ino, &ipage), ZX_OK);
    ipage.WaitOnWriteback();
    Node &node = *ipage->GetAddress<Node>();
    node.footer.nid = ino;
    node.footer.ino = ino + 1;
    ipage.SetDirty();
  }
  {
    LockedPage ipage;
    EXPECT_EQ(node_manager.GetNodePage(ino, &ipage), ZX_ERR_IO_DATA_INTEGRITY);
  }

  // Restored, the inode is reachable again.
  {
    LockedPage ipage;
    ASSERT_EQ(fs().GetNodeVnode().GrabLockedPage(ino, &ipage), ZX_OK);
    ipage.WaitOnWriteback();
    Node &node = *ipage->GetAddress<Node>();
    node.footer.nid = ino;
    node.footer.ino = ino;
    ipage.SetDirty();
  }
  {
    LockedPage ipage;
    EXPECT_EQ(node_manager.GetNodePage(ino, &ipage), ZX_OK);
  }

  ASSERT_EQ(vnode->TruncateInodeBlocks(kLevel1Index), ZX_OK);
  vnode->SetBlockCount(0);
  fs().SyncFs();
}

TEST_F(NodeManagerTest, BlockAddrArrayStaysWithinTheNodeBlock) TA_NO_THREAD_SAFETY_ANALYSIS {
  // An inode's block address array starts at an offset |i_extra_isize| names, so an image can
  // place that start beyond the array. Recovery and GC index node pages directly, without a
  // vnode to reject the inode first, so the page itself must not hand out addresses it does
  // not hold.
  TestFile vnode = env_.CreateFileWithoutParent();
  ASSERT_TRUE(vnode);
  ASSERT_TRUE(vnode->NewInodePage().is_ok());

  LockedPage ipage;
  ASSERT_EQ(fs().GetNodeManager().GetNodePage(vnode->Ino(), &ipage), ZX_OK);
  ipage.WaitOnWriteback();
  NodePage &node_page = ipage.GetPage<NodePage>();
  Inode &inode = ipage->GetAddress<Node>()->i;

  // i_nid[] follows i_addr[], so the first entry past the array is i_nid[0]. Put a value there
  // that no bounded access can report, otherwise an unbounded one reads the zero that slot
  // holds and is indistinguishable from the hole a bounded one reports.
  constexpr block_t kPastTheArray = 0x5a5a5a5a;
  inode.i_nid[0] = kPastTheArray;

  // A start past the end of i_addr[] leaves nothing to read or write.
  inode.i_inline |= kExtraAttr;
  inode.i_extra_isize = uint16_t{kAddrsPerInode * sizeof(uint32_t)};
  EXPECT_EQ(node_page.GetBlockAddr(0), kNullAddr);
  node_page.SetDataBlkaddr(0, kNewAddr);
  EXPECT_EQ(node_page.GetBlockAddr(0), kNullAddr);
  EXPECT_EQ(inode.i_nid[0], kPastTheArray);

  // A start within the array leaves only the entries after it.
  constexpr size_t kStart = kMaxExtraAttrSize / sizeof(uint32_t);
  inode.i_extra_isize = uint16_t{kMaxExtraAttrSize};
  const size_t remaining = kAddrsPerInode - kStart;
  EXPECT_EQ(node_page.GetBlockAddr(remaining), kNullAddr);
  node_page.SetDataBlkaddr(remaining, kNewAddr);
  EXPECT_EQ(node_page.GetBlockAddr(remaining), kNullAddr);
  EXPECT_EQ(inode.i_nid[0], kPastTheArray);

  // The last entry the array does hold is still reachable.
  node_page.SetDataBlkaddr(remaining - 1, kNewAddr);
  EXPECT_EQ(node_page.GetBlockAddr(remaining - 1), kNewAddr);
  EXPECT_EQ(inode.i_addr[kAddrsPerInode - 1], kNewAddr);

  inode.i_inline &= ~kExtraAttr;
  inode.i_addr[kAddrsPerInode - 1] = 0;
  inode.i_nid[0] = 0;
  ipage.reset();
}

TEST_F(NodeManagerTest, IsDnodeDoubleIndirectSubtree) TA_NO_THREAD_SAFETY_ANALYSIS {
  // Test node classification in double-indirect subtrees (files > ~8MB).
  // In double-indirect subtrees, nodes appear in repeating groups of (kNidsPerBlock + 1):
  // 1 Indirect Node followed by kNidsPerBlock Direct Nodes.
  constexpr uint32_t kOfsDoubleIndirectNode = 5 + 2 * kNidsPerBlock;

  TestFile vnode = env_.CreateFileWithoutParent();
  ASSERT_TRUE(vnode);
  ASSERT_TRUE(vnode->NewInodePage().is_ok());

  // Allocate nodes in the double-indirect subtree (level 3).
  const pgoff_t direct_blks = kAddrsPerBlock;
  const pgoff_t indirect_blks = static_cast<const pgoff_t>(kAddrsPerBlock) * kNidsPerBlock;
  const pgoff_t double_indirect_index = kAddrsPerInode + direct_blks * 2 + indirect_blks * 2;

  {
    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, double_indirect_index, &dnode_page), ZX_OK);

    // 1. Verify the leaf Direct Node at level 3 (offset 2043 = kOfsDoubleIndirectNode + 2).
    // Without the fix in NodePage::IsDnode(), IsDnode() erroneously returned false.
    EXPECT_TRUE(dnode_page.GetPage<NodePage>().IsDnode())
        << "Leaf node in double-indirect subtree must be classified as "
           "a Direct Node (Dnode).";
    EXPECT_EQ(dnode_page.GetPage<NodePage>().OfsOfNode(), kOfsDoubleIndirectNode + 2);
    EXPECT_EQ(dnode_page.GetPage<NodePage>().StartBidxOfNode(vnode->GetAddrsPerInode()),
              double_indirect_index);
  }

  // 2. Verify the intermediate Indirect Node at level 2 (offset 2042 = kOfsDoubleIndirectNode + 1).
  // Without the fix in NodePage::IsDnode(), IsDnode() erroneously returned true.
  auto path_or = vnode->GetNodePath(double_indirect_index);
  ASSERT_TRUE(path_or.is_ok());

  nid_t ind_nid;
  {
    LockedPage ipage;
    ASSERT_EQ(fs().GetNodeManager().GetNodePage(vnode->Ino(), &ipage), ZX_OK);
    nid_t dind_nid = ipage.GetPage<NodePage>().GetNid(path_or->offset_in_node[0]);

    LockedPage dind_page;
    ASSERT_EQ(fs().GetNodeManager().GetNodePage(dind_nid, &dind_page), ZX_OK);
    EXPECT_FALSE(dind_page.GetPage<NodePage>().IsDnode())
        << "Double indirect node must not be classified as a Direct Node (Dnode).";
    EXPECT_EQ(dind_page.GetPage<NodePage>().OfsOfNode(), kOfsDoubleIndirectNode);
    ind_nid = dind_page.GetPage<NodePage>().GetNid(path_or->offset_in_node[1]);
  }

  {
    LockedPage ind_page;
    ASSERT_EQ(fs().GetNodeManager().GetNodePage(ind_nid, &ind_page), ZX_OK);
    EXPECT_FALSE(ind_page.GetPage<NodePage>().IsDnode())
        << "Intermediate node in double-indirect subtree must not be "
           "classified as a Direct Node (Dnode).";
    EXPECT_EQ(ind_page.GetPage<NodePage>().OfsOfNode(), kOfsDoubleIndirectNode + 1);
  }

  // Clean up allocated nodes so vnode teardown succeeds cleanly.
  ASSERT_EQ(vnode->TruncateInodeBlocks(double_indirect_index), ZX_OK);
  vnode->SetBlockCount(0);
  fs().SyncFs();
}

void DrainFreeNidsAndResetScan(NodeManager &nm) {
  while (nm.GetFreeNidCount() > 0) {
    ASSERT_TRUE(nm.AllocNid().is_ok());
  }
  nm.SetNextScanNid(0);
}

TEST_F(NodeManagerTest, RejectsInvalidNidsAndCorruptedJournal) TA_NO_THREAD_SAFETY_ANALYSIS {
  NodeManager &nm = fs().GetNodeManager();
  SuperblockInfo &sbi = fs().GetSuperblockInfo();
  const nid_t max_nid = nm.GetMaxNid();

  NodeInfo ni;
  for (nid_t bad : {nid_t{0}, sbi.GetNodeIno(), sbi.GetMetaIno(), max_nid, max_nid + 100}) {
    EXPECT_EQ(nm.GetNodeInfo(bad, ni), ZX_ERR_OUT_OF_RANGE);
    EXPECT_EQ(nm.AddFreeNid(bad), 0);
  }
  EXPECT_EQ(nm.AddFreeNid(sbi.GetRootIno()), 0);
  EXPECT_GT(nm.GetNextFreeNid().value(), sbi.GetRootIno());

  // Inject sentinel NID 0 and OOB NID into NAT journal.
  SummaryBlock *sum = fs().GetSegmentManager().CURSEG_I(CursegType::kCursegHotData)->sum_blk.get();
  const int base = NatsInCursum(*sum);
  RawNatEntry zero_nat = {.version = 0, .ino = 0, .block_addr = kNullAddr};
  RawNatEntry oob_nat = {.version = 0, .ino = max_nid + 100, .block_addr = 4500};
  SetNidInJournal(*sum, base, 0);
  SetNatInJournal(*sum, base, zero_nat);
  SetNidInJournal(*sum, base + 1, max_nid + 100);
  SetNatInJournal(*sum, base + 1, oob_nat);
  UpdateNatsInCursum(*sum, 2);

  ASSERT_NO_FATAL_FAILURE(DrainFreeNidsAndResetScan(nm));
  zx::result allocated = nm.AllocNid();
  ASSERT_TRUE(allocated.is_ok());
  EXPECT_GT(*allocated, sbi.GetRootIno());
  EXPECT_LT(*allocated, max_nid);
  EXPECT_TRUE(sbi.TestCpFlags(CpFlag::kCpErrorFlag));
  sbi.ClearCpFlags(CpFlag::kCpErrorFlag);

  std::vector<TestFile> files;
  std::vector<uint32_t> inos;
  CreateFiles(root(), "journal_flush_", files, inos, kNatJournalEntries);
  ASSERT_TRUE(nm.FlushNatsInJournal());
  EXPECT_TRUE(sbi.TestCpFlags(CpFlag::kCpErrorFlag));
  EXPECT_FALSE(MapTester::IsCachedNat(nm, 0));
  EXPECT_FALSE(MapTester::IsCachedNat(nm, max_nid + 100));
  EXPECT_EQ(NatsInCursum(*sum), 0);

  // Overflowed n_nats is rejected by LookupJournalInCursum, FlushNatsInJournal, and BuildFreeNids.
  sum->n_nats = static_cast<uint16_t>(kNatJournalEntries + 1);
  EXPECT_EQ(LookupJournalInCursum(*sum, JournalType::kNatJournal, root()->Ino(), 0), -1);
  EXPECT_EQ(LookupJournalInCursum(*sum, JournalType::kNatJournal, root()->Ino(), 1), -1);
  sbi.ClearCpFlags(CpFlag::kCpErrorFlag);
  EXPECT_FALSE(nm.FlushNatsInJournal());
  EXPECT_TRUE(sbi.TestCpFlags(CpFlag::kCpErrorFlag));

  sbi.ClearCpFlags(CpFlag::kCpErrorFlag);
  ASSERT_NO_FATAL_FAILURE(DrainFreeNidsAndResetScan(nm));
  ASSERT_TRUE(nm.AllocNid().is_ok());
  EXPECT_TRUE(sbi.TestCpFlags(CpFlag::kCpErrorFlag));

  sum->n_nats = 0;
  sbi.ClearCpFlags(CpFlag::kCpErrorFlag);
  ASSERT_EQ(fs().SyncFs(), ZX_OK);
}

TEST(NodeManagerMountTest, RejectsInvalidNatRegion) {
  auto test_corrupt_sb = [](auto mutate, bool check_backup_fallback) {
    F2fsTestEnv env({.mount = false, .fsck_on_exit = false});
    BcacheMapper &bc = env.device();
    zx::result sb = LoadSuperblock(bc);
    ASSERT_TRUE(sb.is_ok());
    BlockBuffer<Superblock> corrupted;
    std::memcpy(corrupted.get(), (*sb).get(), sizeof(Superblock));
    mutate(*corrupted, bc);

    BlockBuffer block;
    std::memcpy(block.bytes().subspan<kSuperOffset, sizeof(Superblock)>().data(), corrupted.get(),
                sizeof(Superblock));
    ASSERT_EQ(bc.Writeblk(0, block.get()), ZX_OK);
    if (check_backup_fallback) {
      EXPECT_TRUE(LoadSuperblock(bc).is_ok());
    }
    ASSERT_EQ(bc.Writeblk(1, block.get()), ZX_OK);
    EXPECT_EQ(LoadSuperblock(bc).status_value(), ZX_ERR_INVALID_ARGS);

    zx::result vfs = ComponentRunner::CreateRunner(env.loop().dispatcher());
    ASSERT_TRUE(vfs.is_ok());
    EXPECT_EQ(
        F2fs::Create(nullptr, env.TakeDevice(), env.mount_options(), (*vfs).get()).status_value(),
        ZX_ERR_INVALID_ARGS);
  };

  // Overlapping NAT/SSA region (also exercises fallback to backup superblock on block 1).
  test_corrupt_sb([](Superblock &sb, BcacheMapper &) { sb.nat_blkaddr = sb.ssa_blkaddr; }, true);
  // NAT region past Maxblk() with valid NAT/SSA ordering.
  test_corrupt_sb(
      [](Superblock &sb, BcacheMapper &bc) {
        const uint64_t total_nat = uint64_t{sb.segment_count_nat.get()}
                                   << sb.log_blocks_per_seg.get();
        sb.nat_blkaddr = safemath::checked_cast<uint32_t>(bc.Maxblk());
        sb.ssa_blkaddr = safemath::checked_cast<uint32_t>(bc.Maxblk() + total_nat);
      },
      false);
}

TEST_F(NodeManagerTest, ScanNatPageAndBuildFreeNidsHandleCorruptionAndIoErrors)
TA_NO_THREAD_SAFETY_ANALYSIS {
  NodeManager &nm = fs().GetNodeManager();
  SuperblockInfo &sbi = fs().GetSuperblockInfo();

  // Corrupted kNewAddr in on-disk NAT block sets kCpErrorFlag instead of asserting.
  const block_t nat_blk = static_cast<block_t>(MapTester::GetCurrentNatAddr(nm, 0));
  BlockBuffer<NatBlock> orig_nat, bad_nat;
  ASSERT_EQ(fs().GetBc().Readblk(nat_blk, orig_nat.get()), ZX_OK);
  std::memcpy(bad_nat.get(), orig_nat.get(), sizeof(NatBlock));
  bad_nat->entries[100].block_addr = kNewAddr;
  ASSERT_EQ(fs().GetBc().Writeblk(nat_blk, bad_nat.get()), ZX_OK);
  fs().GetMetaVnode().InvalidatePages();

  ASSERT_NO_FATAL_FAILURE(DrainFreeNidsAndResetScan(nm));
  ASSERT_TRUE(nm.AllocNid().is_ok());
  EXPECT_TRUE(sbi.TestCpFlags(CpFlag::kCpErrorFlag));
  ASSERT_EQ(fs().GetBc().Writeblk(nat_blk, orig_nat.get()), ZX_OK);
  fs().GetMetaVnode().InvalidatePages();
  sbi.ClearCpFlags(CpFlag::kCpErrorFlag);

  auto fail_nat_block = [&](block_t blk) {
    ASSERT_NO_FATAL_FAILURE(DrainFreeNidsAndResetScan(nm));
    fs().GetMetaVnode().Writeback(true, true);
    fs().GetMetaVnode().InvalidatePages();
    const uint64_t sector = static_cast<uint64_t>(blk) * kDefaultSectorsPerBlock;
    env_.SetDeviceHook([sector](const BlockFifoRequest &req, const zx::vmo *) {
      return req.dev_offset == sector ? ZX_ERR_IO : ZX_OK;
    });
    EXPECT_EQ(nm.AllocNid().status_value(), ZX_ERR_IO);
    env_.SetDeviceHook(nullptr);
    sbi.ClearCpFlags(CpFlag::kCpErrorFlag);
  };

  // Fault first NAT block.
  ASSERT_NO_FATAL_FAILURE(fail_nat_block(nat_blk));
  EXPECT_TRUE(nm.AllocNid().is_ok());

  // Fault second NAT block while an uncheckpointed NID exists in the first block; BuildFreeNids()
  // must still prune nat_cache_ before returning ZX_ERR_IO.
  TestFile uncheckpointed = root().CreateFile("uncheckpointed_nid_file");
  ASSERT_TRUE(uncheckpointed);
  const nid_t uncheckpointed_ino = uncheckpointed->Ino();
  ASSERT_LT(uncheckpointed_ino, kNatEntryPerBlock);
  const block_t second_nat_blk =
      static_cast<block_t>(MapTester::GetCurrentNatAddr(nm, kNatEntryPerBlock));
  ASSERT_NE(second_nat_blk, nat_blk);
  ASSERT_NO_FATAL_FAILURE(fail_nat_block(second_nat_blk));
  ASSERT_GT(nm.GetFreeNidCount(), 0u);
  while (nm.GetFreeNidCount() > 0) {
    zx::result next = nm.AllocNid();
    ASSERT_TRUE(next.is_ok());
    EXPECT_NE(*next, uncheckpointed_ino);
  }
}

TEST_F(NodeManagerTest, RecoverInodePageAndNodeAddressValidation) TA_NO_THREAD_SAFETY_ANALYSIS {
  NodeManager &nm = fs().GetNodeManager();
  SuperblockInfo &sbi = fs().GetSuperblockInfo();

  // RecoverInodePage rejects invalid/allocated NIDs and out-of-space counts without asserting.
  {
    LockedPage scratch;
    ASSERT_EQ(fs().GetNodeVnode().GrabLockedPage(nm.GetMaxNid() + 10, &scratch), ZX_OK);
    auto cleanup = fit::defer([&] {
      scratch.WaitOnWriteback();
      scratch.Invalidate();
    });
    scratch.Zero();
    NodePage &crafted = scratch.GetPage<NodePage>();
    for (nid_t bad : {nid_t{0}, nm.GetMaxNid(), sbi.GetRootIno()}) {
      crafted.FillNodeFooter(bad, bad, 0);
      EXPECT_EQ(nm.RecoverInodePage(crafted), ZX_ERR_IO_DATA_INTEGRITY);
    }
    LockedPage root_page;
    ASSERT_EQ(nm.GetNodePage(sbi.GetRootIno(), &root_page), ZX_OK);
    EXPECT_GT(root_page->GetAddress<Node>()->i.i_size.get(), uint64_t{0});

    const nid_t free_ino = nm.AllocNid().value();
    nm.AddFreeNid(free_ino);
    crafted.FillNodeFooter(free_ino, free_ino, 0);
    const block_t saved_blocks = sbi.GetValidBlockCount();
    sbi.SetValidBlockCount(sbi.GetTotalBlockCount());
    EXPECT_EQ(nm.RecoverInodePage(crafted), ZX_ERR_NO_SPACE);
    sbi.SetValidBlockCount(saved_blocks);
    const nid_t saved_nodes = sbi.GetValidNodeCount();
    sbi.SetValidNodeCount(sbi.GetMaxNodeCount());
    EXPECT_EQ(nm.RecoverInodePage(crafted), ZX_ERR_NO_SPACE);
    sbi.SetValidNodeCount(saved_nodes);
  }

  // GetNodePage / GetNodePages reject non-main addresses and uncached kNewAddr.
  TestFile file = root().CreateFile("invalid_blk_addr_file");
  ASSERT_TRUE(file);
  ASSERT_EQ(fs().SyncFs(), ZX_OK);
  const nid_t file_ino = file->Ino();
  block_t orig_addr = kNullAddr;
  MapTester::GetCachedNatEntryBlockAddress(nm, file_ino, orig_addr);
  fs().GetNodeVnode().InvalidatePages();

  constexpr block_t kNonMainAddr = 10;
  for (auto [addr, expected] : std::initializer_list<std::pair<block_t, zx_status_t>>{
           {kNonMainAddr, ZX_ERR_OUT_OF_RANGE}, {kNewAddr, ZX_ERR_IO_DATA_INTEGRITY}}) {
    MapTester::SetCachedNatEntryBlockAddress(nm, file_ino, addr);
    LockedPage page;
    EXPECT_EQ(nm.GetNodePage(file_ino, &page), expected);
    EXPECT_EQ(nm.GetNodePages({file_ino}).status_value(), expected);
  }
  MapTester::SetCachedNatEntryBlockAddress(nm, file_ino, orig_addr);

  // TruncateNode tolerates non-main address, zero valid_node_count, kNullAddr, and OOB NID.
  TestFile orphan = env_.CreateFileWithoutParent();
  ASSERT_TRUE(orphan && orphan->NewInodePage().is_ok());
  ASSERT_EQ(fs().SyncFs(), ZX_OK);
  const nid_t orphan_ino = orphan->Ino();
  MapTester::SetCachedNatEntryBlockAddress(nm, orphan_ino, kNonMainAddr);
  const nid_t saved_nodes = sbi.GetValidNodeCount();
  sbi.SetValidNodeCount(0);
  for (nid_t nid : {orphan_ino, orphan_ino, nm.GetMaxNid()}) {
    nm.TruncateNode(nid);
    EXPECT_TRUE(sbi.TestCpFlags(CpFlag::kCpErrorFlag));
    sbi.ClearCpFlags(CpFlag::kCpErrorFlag);
  }
  sbi.SetValidNodeCount(saved_nodes);
  orphan->SetBlockCount(0);
  ASSERT_EQ(fs().SyncFs(), ZX_OK);
}

TEST_F(NodeManagerTest, AllocationRollbackAndCollidingNidGuards) TA_NO_THREAD_SAFETY_ANALYSIS {
  NodeManager &nm = fs().GetNodeManager();

  // Already-allocated NID returned by AllocNid must not be purged or re-freed.
  // Create existing first so it takes the lowest user NID (4) and AddFreeNid(existing_ino)
  // always makes it the next NID returned by AllocNid().
  TestFile existing = root().CreateFile("existing_live_file");
  TestFile target = root().CreateFile("rollback_target");
  ASSERT_TRUE(existing && target);
  const nid_t existing_ino = existing->Ino();
  ASSERT_EQ(fs().SyncFs(), ZX_OK);

  auto inject_collision = [&](NodeManager &mgr) {
    ASSERT_EQ(mgr.AddFreeNid(existing_ino), 1);
    ASSERT_EQ(mgr.GetNextFreeNid().value(), existing_ino);
  };
  EXPECT_EQ(nm.NewNodePage(existing_ino, existing_ino, false, 0).status_value(),
            ZX_ERR_IO_DATA_INTEGRITY);

  inject_collision(nm);
  zx::result path = target->GetNodePath(kAddrsPerInode);
  ASSERT_TRUE(path.is_ok());
  EXPECT_EQ(nm.GetLockedDnodePage(*path, false).status_value(), ZX_ERR_IO_DATA_INTEGRITY);
  EXPECT_GT(nm.GetNextFreeNid().value(), existing_ino);

  inject_collision(nm);
  std::vector<uint8_t> big_xattr(256, 0x42);
  EXPECT_EQ(
      target->SetExtendedAttribute(XattrIndex::kUser, "big_xattr", big_xattr, XattrOption::kCreate),
      ZX_ERR_IO_DATA_INTEGRITY);
  EXPECT_EQ(target->XattrNid(), 0u);
  EXPECT_GT(nm.GetNextFreeNid().value(), existing_ino);

  // Dir::CreateWithMode must preserve existing live node whether uncached or cached.
  existing.Close();
  target.Close();
  env_.Remount();
  NodeManager &rnm = fs().GetNodeManager();
  SuperblockInfo &rsbi = fs().GetSuperblockInfo();
  NodeInfo orig_ni, after_ni;
  ASSERT_EQ(rnm.GetNodeInfo(existing_ino, orig_ni), ZX_OK);
  const nid_t saved_nodes = rsbi.GetValidNodeCount();
  const nid_t saved_inodes = rsbi.GetValidInodeCount();

  TestFile reopened;
  for (const char *name : {"colliding_uncached", "colliding_cached"}) {
    inject_collision(rnm);
    EXPECT_EQ(root()->Create(name, fs::CreationType::kFile).status_value(),
              ZX_ERR_IO_DATA_INTEGRITY);
    EXPECT_GT(rnm.GetNextFreeNid().value(), existing_ino);
    ASSERT_EQ(rnm.GetNodeInfo(existing_ino, after_ni), ZX_OK);
    EXPECT_EQ(after_ni.blk_addr, orig_ni.blk_addr);
    EXPECT_EQ(rsbi.GetValidNodeCount(), saved_nodes);
    EXPECT_EQ(rsbi.GetValidInodeCount(), saved_inodes);
    if (!reopened) {
      reopened = root().OpenFile("existing_live_file");
      ASSERT_TRUE(reopened);
      EXPECT_EQ(reopened->Ino(), existing_ino);
    }
  }
  reopened.Close();
  ASSERT_EQ(fs().SyncFs(), ZX_OK);

  // Multi-level allocation failure in GetLockedDnodePage rolls back cleanly without dangling NID.
  {
    TestFile vnode = env_.CreateFileWithoutParent();
    ASSERT_TRUE(vnode && vnode->NewInodePage().is_ok());
    const nid_t init_nodes = rsbi.GetValidNodeCount();
    const block_t saved_blocks = rsbi.GetValidBlockCount();
    rsbi.SetValidBlockCount(rsbi.GetTotalBlockCount() - 1);
    zx::result l2_path = vnode->GetNodePath(kLevel2Index);
    ASSERT_TRUE(l2_path.is_ok());
    EXPECT_EQ(rnm.GetLockedDnodePage(*l2_path, false).status_value(), ZX_ERR_NO_SPACE);
    rsbi.SetValidBlockCount(saved_blocks);
    EXPECT_EQ(l2_path->num_new_nodes, 0u);
    EXPECT_EQ(rsbi.GetValidNodeCount(), init_nodes);
    LockedPage ipage;
    ASSERT_EQ(rnm.GetNodePage(vnode->Ino(), &ipage), ZX_OK);
    EXPECT_EQ(ipage.GetPage<NodePage>().GetNid(kNodeInd1Block), 0u);
    ipage.reset();
    ASSERT_EQ(fs().SyncFs(), ZX_OK);
    LockedPage dnode_page;
    ASSERT_EQ(GetLockedDnodePage(*vnode, kLevel2Index, &dnode_page), ZX_OK);
    dnode_page.reset();
    ASSERT_EQ(vnode->TruncateInodeBlocks(kLevel2Index), ZX_OK);
    vnode->SetBlockCount(0);
    ASSERT_EQ(fs().SyncFs(), ZX_OK);
  }
}

TEST_F(NodeManagerTest, GetNodePagesDeduplicatesAndHandlesCyclesAndHardLinkReadahead)
TA_NO_THREAD_SAFETY_ANALYSIS {
  // 1. Clean-volume hard-link readahead must not self-deadlock.
  nid_t linked_ino = 0;
  {
    TestFile file_a = root().CreateFile("hardlink_a");
    ASSERT_TRUE(file_a);
    linked_ino = file_a->Ino();
    ASSERT_EQ(root()->Link("hardlink_b", fbl::RefPtr<File>(file_a.get())), ZX_OK);
  }
  env_.Remount();
  {
    fbl::RefPtr<fs::Vnode> vnode;
    ASSERT_EQ(root()->Lookup("hardlink_a", &vnode), ZX_OK);
    EXPECT_EQ(fbl::RefPtr<VnodeF2fs>::Downcast(std::move(vnode))->Ino(), linked_ino);
  }

  // 2. Direct GetNodePages() deduplication, descending-order sorting, and invalid readahead.
  NodeManager &nm = fs().GetNodeManager();
  nid_t ino1 = 0, ino2 = 0;
  {
    TestFile f1 = root().CreateFile("ra_file_1");
    TestFile f2 = root().CreateFile("ra_file_2");
    ASSERT_TRUE(f1 && f2);
    ino1 = f1->Ino();
    ino2 = f2->Ino();
  }
  ASSERT_EQ(fs().SyncFs(), ZX_OK);
  fs().GetNodeVnode().InvalidatePages();
  zx::result p1 = nm.GetNodePages({ino1, ino1});
  ASSERT_TRUE(p1.is_ok() && p1->size() == 1u);
  EXPECT_EQ((*p1)[0].GetPage<NodePage>().NidOfNode(), ino1);
  p1->clear();
  fs().GetNodeVnode().InvalidatePages();
  zx::result p2 = nm.GetNodePages({ino2, ino1, ino2, nm.GetMaxNid() + 100});
  ASSERT_TRUE(p2.is_ok() && p2->size() == 2u);
  EXPECT_EQ((*p2)[0].GetPage<NodePage>().NidOfNode(), ino2);
  p2->clear();

  // 3. Self cycles in inode and indirect nodes return ZX_ERR_NOT_FOUND without deadlocking.
  {
    auto set_nid = [&](nid_t page_nid, size_t off, nid_t val) {
      LockedPage page;
      ASSERT_EQ(nm.GetNodePage(page_nid, &page), ZX_OK);
      page.WaitOnWriteback();
      page.GetPage<NodePage>().SetNid(off, val);
      page.SetDirty();
    };
    TestFile cycle_file = env_.CreateFileWithoutParent();
    ASSERT_TRUE(cycle_file && cycle_file->NewInodePage().is_ok());
    ASSERT_NO_FATAL_FAILURE(set_nid(cycle_file->Ino(), kNodeDir1Block, cycle_file->Ino()));
    zx::result path = cycle_file->GetNodePath(kAddrsPerInode);
    ASSERT_TRUE(path.is_ok());
    EXPECT_EQ(nm.FindLockedDnodePage(*path).status_value(), ZX_ERR_NOT_FOUND);
    EXPECT_EQ(nm.GetLockedDnodePage(*path, false).status_value(), ZX_ERR_NOT_FOUND);
    ASSERT_NO_FATAL_FAILURE(set_nid(cycle_file->Ino(), kNodeDir1Block, 0));

    Level2Tree tree;
    ASSERT_NO_FATAL_FAILURE(BuildLevel2Tree(*cycle_file, &tree));
    ASSERT_NO_FATAL_FAILURE(
        set_nid(tree.indirect_nid, tree.path.offset_in_node[1], tree.indirect_nid));
    EXPECT_EQ(nm.FindLockedDnodePage(tree.path).status_value(), ZX_ERR_NOT_FOUND);
    EXPECT_EQ(nm.GetLockedDnodePage(tree.path, false).status_value(), ZX_ERR_NOT_FOUND);
    ASSERT_NO_FATAL_FAILURE(
        set_nid(tree.indirect_nid, tree.path.offset_in_node[1], tree.direct_nid));
    ASSERT_EQ(cycle_file->TruncateInodeBlocks(kLevel2Index), ZX_OK);
    cycle_file->SetBlockCount(0);
    ASSERT_EQ(fs().SyncFs(), ZX_OK);
  }

  // 4. Corrupted primary de.ino in inline directory exercises FindInInlineDir() error path cleanly.
  {
    TestDir subdir = root().CreateDir("corrupt_ra_dir");
    TestFile bad = subdir.CreateFile("bad_entry");
    TestFile good = subdir.CreateFile("good_entry");
    ASSERT_TRUE(subdir && bad && good);
    const nid_t bad_ino = bad->Ino();
    bad.Close();
    good.Close();
    LockedPage ipage;
    ASSERT_EQ(nm.GetNodePage(subdir->Ino(), &ipage), ZX_OK);
    ipage.WaitOnWriteback();
    for (DirEntry &de : subdir->GetInodeLayout().InlineDentries(ipage->GetAddress<Node>()->i)) {
      if (de.ino == bad_ino) {
        de.ino = nm.GetMaxNid() + 100;
        break;
      }
    }
    ipage.SetDirty();
  }
  env_.Remount();
  TestDir subdir = root().OpenDir("corrupt_ra_dir");
  ASSERT_TRUE(subdir);
  fbl::RefPtr<fs::Vnode> vnode;
  EXPECT_EQ(subdir->Lookup("bad_entry", &vnode), ZX_ERR_NOT_FOUND);
  EXPECT_EQ(subdir->Lookup("good_entry", &vnode), ZX_OK);
}

}  // namespace
}  // namespace f2fs
