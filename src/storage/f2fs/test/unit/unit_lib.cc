// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "unit_lib.h"

#include <lib/zircon-internal/thread_annotations.h>

#include <gtest/gtest.h>
#include <safemath/checked_math.h>
#include <safemath/safe_conversions.h>

#include "src/storage/f2fs/f2fs.h"
#include "src/storage/lib/block_client/cpp/fake_block_device.h"
#include "src/storage/lib/vfs/cpp/shared_mutex.h"

namespace f2fs {

void MapTester::CheckNodeLevel(F2fs *fs, VnodeF2fs *vn, uint32_t level) {
  LockedPage ipage;
  ASSERT_EQ(fs->GetNodeManager().GetNodePage(vn->Ino(), &ipage), ZX_OK);
  Inode &inode = ipage->GetAddress<Node>()->i;

  uint32_t i;
  for (i = 0; i < level; ++i)
    ASSERT_NE(inode.i_nid[i], 0U);

  for (; i < kNidsPerInode; ++i)
    ASSERT_EQ(inode.i_nid[i], 0U);
}

void MapTester::CheckNidsFree(F2fs *fs, std::unordered_set<nid_t> &nids) {
  NodeManager &nm_i = fs->GetNodeManager();

  std::lock_guard lock(nm_i.free_nid_tree_lock_);
  for (auto nid : nids) {
    bool found = false;
    for (const auto &iter : nm_i.free_nid_tree_) {
      if (iter == nid) {
        found = true;
        break;
      }
    }
    ASSERT_TRUE(found);
  }
}

void MapTester::CheckNidsInuse(F2fs *fs, std::unordered_set<nid_t> &nids) {
  NodeManager &nm_i = fs->GetNodeManager();

  std::lock_guard lock(nm_i.free_nid_tree_lock_);
  for (auto nid : nids) {
    bool found = false;
    for (const auto &iter : nm_i.free_nid_tree_) {
      if (iter == nid) {
        found = true;
        break;
      }
    }
    ASSERT_FALSE(found);
  }
}

void MapTester::CheckBlkaddrsFree(F2fs *fs, std::unordered_set<block_t> &blkaddrs) {
  SuperblockInfo &superblock_info = fs->GetSuperblockInfo();
  for (auto blkaddr : blkaddrs) {
    SegmentManager &manager = fs->GetSegmentManager();
    const SegmentEntry &se = manager.GetSegmentEntry(manager.GetSegmentNumber(blkaddr));
    uint32_t offset = manager.GetSegOffFromSeg0(blkaddr) & (superblock_info.GetBlocksPerSeg() - 1);
    ASSERT_EQ(se.ckpt_valid_map.GetOne(ToMsbFirst(offset)), false);
  }
}

void MapTester::CheckBlkaddrsInuse(F2fs *fs, std::unordered_set<block_t> &blkaddrs) {
  SuperblockInfo &superblock_info = fs->GetSuperblockInfo();
  for (auto blkaddr : blkaddrs) {
    SegmentManager &manager = fs->GetSegmentManager();
    const SegmentEntry &se = manager.GetSegmentEntry(manager.GetSegmentNumber(blkaddr));
    uint32_t offset = manager.GetSegOffFromSeg0(blkaddr) & (superblock_info.GetBlocksPerSeg() - 1);
    ASSERT_NE(se.ckpt_valid_map.GetOne(ToMsbFirst(offset)), false);
  }
}

void MapTester::CheckDnodePage(NodePage &page, nid_t exp_nid) {
  ASSERT_EQ(page.NidOfNode(), exp_nid);
  ASSERT_EQ(page.GetBlockAddr(1U), 0U);
}

bool MapTester::IsCachedNat(NodeManager &node_manager, nid_t n) {
  fs::SharedLock nat_lock(node_manager.nat_tree_lock_);
  auto entry = node_manager.nat_cache_.find(n);
  return entry != node_manager.nat_cache_.end();
}

void MapTester::RemoveTruncatedNode(NodeManager &node_manager, std::vector<nid_t> &nids) {
  fs::SharedLock nat_lock(node_manager.nat_tree_lock_);
  for (auto iter = nids.begin(); iter != nids.end();) {
    auto cache_entry = node_manager.nat_cache_.find(*iter);
    if (cache_entry != node_manager.nat_cache_.end()) {
      if ((*cache_entry).GetBlockAddress() == kNullAddr) {
        iter = nids.erase(iter);
      } else {
        ++iter;
      }
    }
  }
}

void MapTester::DoWriteNat(F2fs *fs, nid_t nid, block_t blkaddr, uint8_t version) {
  NodeManager *nm_i = &fs->GetNodeManager();
  std::unique_ptr<NatEntry> nat_entry = std::make_unique<NatEntry>();
  auto cache_entry = nat_entry.get();

  cache_entry->SetNid(nid);

  ZX_ASSERT(!(*cache_entry).fbl::WAVLTreeContainable<std::unique_ptr<NatEntry>>::InContainer());

  std::lock_guard nat_lock(nm_i->nat_tree_lock_);
  nm_i->nat_cache_.insert(std::move(nat_entry));

  ZX_ASSERT(!(*cache_entry).fbl::DoublyLinkedListable<NatEntry *>::InContainer());
  nm_i->clean_nat_list_.push_back(cache_entry);
  ++nm_i->nat_entries_count_;

  cache_entry->ClearCheckpointed();
  cache_entry->SetBlockAddress(blkaddr);
  cache_entry->SetVersion(version);
  ZX_ASSERT((*cache_entry).fbl::DoublyLinkedListable<NatEntry *>::InContainer());
  nm_i->clean_nat_list_.erase(*cache_entry);
  ZX_ASSERT(!(*cache_entry).fbl::DoublyLinkedListable<NatEntry *>::InContainer());
  nm_i->dirty_nat_list_.push_back(cache_entry);
}

void MapTester::DoWriteSit(F2fs *fs, CursegType type, uint32_t exp_segno,
                           block_t *new_blkaddr) TA_NO_THREAD_SAFETY_ANALYSIS {
  SuperblockInfo &superblock_info = fs->GetSuperblockInfo();
  SegmentManager &segment_manager = fs->GetSegmentManager();

  if (!segment_manager.HasCursegSpace(type)) {
    segment_manager.AllocateSegmentByDefault(type, false);
  }

  CursegInfo *curseg = segment_manager.CURSEG_I(type);
  if (exp_segno != kNullSegNo) {
    ASSERT_EQ(curseg->segno, exp_segno);
  }

  std::lock_guard curseg_lock(curseg->curseg_mutex);
  *new_blkaddr = segment_manager.NextFreeBlkAddr(type);
  uint32_t old_cursegno = curseg->segno;

  segment_manager.RefreshNextBlkoff(curseg);
  superblock_info.IncBlockCount(curseg->alloc_type);

  segment_manager.RefreshSitEntry(kNullSegNo, *new_blkaddr);
  segment_manager.LocateDirtySegment(old_cursegno);

  if (!segment_manager.HasCursegSpace(type)) {
    segment_manager.AllocateSegmentByDefault(type, false);
  }
}

void MapTester::RemoveAllNatEntries(NodeManager &manager) {
  std::lock_guard nat_lock(manager.nat_tree_lock_);
  for (auto &nat_entry : manager.nat_cache_) {
    ZX_ASSERT((nat_entry).fbl::DoublyLinkedListable<NatEntry *>::InContainer());
    manager.clean_nat_list_.erase(nat_entry);
    ZX_ASSERT((nat_entry).fbl::WAVLTreeContainable<std::unique_ptr<NatEntry>>::InContainer());
    --manager.nat_entries_count_;
  }
  manager.nat_cache_.clear();
}

nid_t MapTester::ScanFreeNidList(NodeManager &manager) {
  std::lock_guard free_nid_lock(manager.free_nid_tree_lock_);
  return manager.free_nid_tree_.empty() ? 0 : *manager.free_nid_tree_.rbegin();
}

void MapTester::GetCachedNatEntryBlockAddress(NodeManager &manager, nid_t nid, block_t &out) {
  fs::SharedLock nat_lock(manager.nat_tree_lock_);
  auto entry = manager.nat_cache_.find(nid);
  ASSERT_TRUE(entry != manager.nat_cache_.end());
  ASSERT_EQ(entry->GetNodeInfo().nid, nid);
  out = entry->GetBlockAddress();
}

void MapTester::SetCachedNatEntryBlockAddress(NodeManager &manager, nid_t nid, block_t address) {
  std::lock_guard nat_lock(manager.nat_tree_lock_);
  auto entry = manager.nat_cache_.find(nid);
  ASSERT_TRUE(entry != manager.nat_cache_.end());
  ASSERT_EQ(entry->GetNodeInfo().nid, nid);
  entry->SetBlockAddress(address);
}

void MapTester::SetCachedNatEntryCheckpointed(NodeManager &manager, nid_t nid) {
  std::lock_guard nat_lock(manager.nat_tree_lock_);
  auto entry = manager.nat_cache_.find(nid);
  ASSERT_TRUE(entry != manager.nat_cache_.end());
  ASSERT_EQ(entry->GetNodeInfo().nid, nid);
  entry->SetCheckpointed();
  ASSERT_TRUE(entry->IsCheckpointed());
}

zx_status_t MkfsTester::InitAndGetDeviceInfo(MkfsWorker &mkfs) {
  if (zx_status_t ret = mkfs.InitGlobalParameters(); ret != ZX_OK) {
    return ret;
  }
  return mkfs.GetDeviceInfo();
}

zx::result<std::unique_ptr<BcacheMapper>> MkfsTester::FormatDevice(MkfsWorker &mkfs) {
  if (zx_status_t ret = mkfs.FormatDevice(); ret != ZX_OK)
    return zx::error(ret);
  return zx::ok(std::move(mkfs.bc_));
}

zx_status_t GcTester::DoGarbageCollect(SegmentManager &manager, uint32_t segno, GcType gc_type) {
  std::lock_guard lock(f2fs::GetGlobalLock());
  return manager.DoGarbageCollect(segno, gc_type);
}

zx_status_t GcTester::GcDataSegment(SegmentManager &manager, const SummaryBlock &sum_blk,
                                    unsigned int segno, GcType gc_type) {
  std::lock_guard lock(f2fs::GetGlobalLock());
  return manager.GcDataSegment(sum_blk, segno, gc_type);
}

void DeviceTester::SetHook(F2fs *fs, DeviceTester::Hook hook) {
  fs->GetBc().ForEachBcache([](Bcache *f2fs_device) {
    static_cast<block_client::FakeBlockDevice *>(f2fs_device->GetDevice())->Pause();
  });
  fs->GetBc().ForEachBcache([hook](Bcache *f2fs_device) {
    static_cast<block_client::FakeBlockDevice *>(f2fs_device->GetDevice())->set_hook(hook);
  });
  fs->GetBc().ForEachBcache([](Bcache *f2fs_device) {
    static_cast<block_client::FakeBlockDevice *>(f2fs_device->GetDevice())->Resume();
  });
}

}  // namespace f2fs
