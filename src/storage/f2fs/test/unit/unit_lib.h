// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_STORAGE_F2FS_TEST_UNIT_UNIT_LIB_H_
#define SRC_STORAGE_F2FS_TEST_UNIT_UNIT_LIB_H_

#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>

#include <unordered_set>

#include <gtest/gtest.h>

#include "src/storage/f2fs/common.h"
#include "src/storage/f2fs/component_runner.h"
#include "src/storage/f2fs/dir.h"
#include "src/storage/f2fs/f2fs.h"
#include "src/storage/f2fs/file.h"
#include "src/storage/f2fs/file_cache.h"
#include "src/storage/f2fs/fsck.h"
#include "src/storage/f2fs/inspect.h"
#include "src/storage/f2fs/mkfs.h"
#include "src/storage/f2fs/mount.h"
#include "src/storage/f2fs/node_page.h"
#include "src/storage/f2fs/reader.h"
#include "src/storage/f2fs/storage_buffer.h"
#include "src/storage/f2fs/superblock_info.h"
#include "src/storage/f2fs/vnode_cache.h"
#include "src/storage/f2fs/writeback.h"

namespace f2fs {
constexpr uint64_t kSectorCount50MiB = 102400;
constexpr uint64_t kSectorCount100MiB = 204800;
constexpr uint64_t kDefaultSectorCount = kSectorCount50MiB;
class MapTester {
 public:
  static void CheckNodeLevel(F2fs *fs, VnodeF2fs *vn, uint32_t level);
  static void CheckNidsFree(F2fs *fs, std::unordered_set<nid_t> &nids);
  static void CheckNidsInuse(F2fs *fs, std::unordered_set<nid_t> &nids);
  static void CheckBlkaddrsFree(F2fs *fs, std::unordered_set<block_t> &blkaddrs);
  static void CheckBlkaddrsInuse(F2fs *fs, std::unordered_set<block_t> &blkaddrs);
  static void CheckDnodePage(NodePage &page, nid_t exp_nid);
  static void DoWriteNat(F2fs *fs, nid_t nid, block_t blkaddr, uint8_t version);
  static void DoWriteSit(F2fs *fs, CursegType type, uint32_t exp_segno, block_t *new_blkaddr);
  static void RemoveTruncatedNode(NodeManager &node_manager, std::vector<nid_t> &nids)
      __TA_EXCLUDES(node_manager.nat_tree_lock_);
  static bool IsCachedNat(NodeManager &node_manager, nid_t n)
      __TA_EXCLUDES(node_manager.nat_tree_lock_);
  static void RemoveAllNatEntries(NodeManager &manager) __TA_EXCLUDES(manager.nat_tree_lock_);
  static nid_t ScanFreeNidList(NodeManager &manager) __TA_EXCLUDES(manager.free_nid_tree_lock_);
  static void GetCachedNatEntryBlockAddress(NodeManager &manager, nid_t nid, block_t &out)
      __TA_EXCLUDES(manager.nat_tree_lock_);
  static void SetCachedNatEntryBlockAddress(NodeManager &manager, nid_t nid, block_t address)
      __TA_EXCLUDES(manager.nat_tree_lock_);
  static void SetCachedNatEntryCheckpointed(NodeManager &manager, nid_t nid)
      __TA_EXCLUDES(manager.nat_tree_lock_);
  static nid_t GetNextFreeNidInList(NodeManager &manager)
      __TA_EXCLUDES(manager.free_nid_tree_lock_) {
    std::lock_guard nat_lock(manager.free_nid_tree_lock_);
    return manager.free_nid_tree_.empty() ? 0 : *manager.free_nid_tree_.begin();
  }
  static void GetNatCacheEntryCount(NodeManager &manager, size_t &num_tree, size_t &num_clean,
                                    size_t &num_dirty) __TA_EXCLUDES(manager.nat_tree_lock_) {
    std::lock_guard nat_lock(manager.nat_tree_lock_);
    num_tree = manager.nat_cache_.size();
    num_clean = manager.clean_nat_list_.size_slow();
    num_dirty = manager.dirty_nat_list_.size_slow();
  }
  static void SetNatCount(NodeManager &manager, uint32_t count) {
    manager.nat_entries_count_ = count;
  }
  static pgoff_t GetCurrentNatAddr(NodeManager &manager, nid_t start) {
    return manager.CurrentNatAddr(start);
  }
  static void CacheNatEntry(NodeManager &manager, nid_t nid, RawNatEntry &raw_entry) {
    manager.CacheNatEntry(nid, raw_entry);
  }
};

class MkfsTester {
 public:
  static GlobalParameters &GetGlobalParameters(MkfsWorker &mkfs) { return mkfs.params_; }

  static zx_status_t InitAndGetDeviceInfo(MkfsWorker &mkfs);
  static zx::result<std::unique_ptr<BcacheMapper>> FormatDevice(MkfsWorker &mkfs);
};

class GcTester {
 public:
  static zx_status_t DoGarbageCollect(SegmentManager &manager, uint32_t segno, GcType gc_type)
      __TA_EXCLUDES(f2fs::GetGlobalLock());
  static zx_status_t GcDataSegment(SegmentManager &manager, const SummaryBlock &sum_blk,
                                   unsigned int segno, GcType gc_type)
      __TA_EXCLUDES(f2fs::GetGlobalLock());
};

class DeviceTester {
 public:
  using Hook = std::function<zx_status_t(const BlockFifoRequest &request, const zx::vmo *vmo)>;
  static void SetHook(F2fs *fs, Hook hook);
};

}  // namespace f2fs

#endif  // SRC_STORAGE_F2FS_TEST_UNIT_UNIT_LIB_H_
