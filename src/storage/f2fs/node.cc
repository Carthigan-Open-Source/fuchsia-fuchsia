// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/storage/f2fs/node.h"

#include <algorithm>
#include <array>

#include <safemath/checked_math.h>

#include "src/storage/f2fs/bcache.h"
#include "src/storage/f2fs/f2fs.h"
#include "src/storage/f2fs/file_cache.h"
#include "src/storage/f2fs/inspect.h"
#include "src/storage/f2fs/node_page.h"
#include "src/storage/f2fs/segment.h"
#include "src/storage/f2fs/superblock_info.h"
#include "src/storage/f2fs/vnode.h"
#include "src/storage/lib/vfs/cpp/shared_mutex.h"

namespace f2fs {

NodeManager::NodeManager(F2fs *fs) : fs_(fs), superblock_info_(fs_->GetSuperblockInfo()) {}

NodeManager::NodeManager(SuperblockInfo *sbi) : superblock_info_(*sbi) {}

void NodeManager::SetNatCacheDirty(NatEntry &ne) {
  ZX_ASSERT(clean_nat_list_.erase(ne) != nullptr);
  dirty_nat_list_.push_back(&ne);
}

void NodeManager::ClearNatCacheDirty(NatEntry &ne) {
  ZX_ASSERT(dirty_nat_list_.erase(ne) != nullptr);
  clean_nat_list_.push_back(&ne);
}

void NodeManager::NodeInfoFromRawNat(NodeInfo &ni, RawNatEntry &raw_ne) {
  ni.ino = raw_ne.ino;
  ni.blk_addr = raw_ne.block_addr;
  ni.version = raw_ne.version;
}

zx::result<nid_t> NodeManager::GetNextFreeNid() {
  fs::SharedLock free_nid_lock(free_nid_tree_lock_);
  if (free_nid_tree_.empty()) {
    return zx::error(ZX_ERR_NO_RESOURCES);
  }
  return zx::ok(*free_nid_tree_.begin());
}

void NodeManager::GetNatBitmap(void *out) {
  CloneBits(out, nat_bitmap_, 0, GetBitSize(nat_bitmap_size_));
  CloneBits(nat_prev_bitmap_, nat_bitmap_, 0, GetBitSize(nat_bitmap_size_));
}

pgoff_t NodeManager::CurrentNatAddr(nid_t start) {
  pgoff_t block_off;
  pgoff_t block_addr;
  pgoff_t seg_off;

  block_off = NatBlockOffset(start);
  seg_off = block_off >> superblock_info_.GetLogBlocksPerSeg();

  block_addr =
      static_cast<pgoff_t>(nat_blkaddr_ + (seg_off << superblock_info_.GetLogBlocksPerSeg() << 1) +
                           (block_off & ((1 << superblock_info_.GetLogBlocksPerSeg()) - 1)));

  if (nat_bitmap_.GetOne(ToMsbFirst(block_off)))
    block_addr += superblock_info_.GetBlocksPerSeg();

  return block_addr;
}

bool NodeManager::IsUpdatedNatPage(nid_t start) {
  pgoff_t block_off;

  block_off = NatBlockOffset(start);

  return nat_bitmap_.GetOne(ToMsbFirst(block_off)) ^ nat_prev_bitmap_.GetOne(ToMsbFirst(block_off));
}

pgoff_t NodeManager::NextNatAddr(pgoff_t block_addr) {
  block_addr -= nat_blkaddr_;
  if ((block_addr >> superblock_info_.GetLogBlocksPerSeg()) % 2)
    block_addr -= superblock_info_.GetBlocksPerSeg();
  else
    block_addr += superblock_info_.GetBlocksPerSeg();

  return block_addr + nat_blkaddr_;
}

void NodeManager::SetToNextNat(nid_t start_nid) {
  pgoff_t block_off = NatBlockOffset(start_nid);

  if (nat_bitmap_.GetOne(ToMsbFirst(block_off)))
    nat_bitmap_.ClearOne(ToMsbFirst(block_off));
  else
    nat_bitmap_.SetOne(ToMsbFirst(block_off));
}

bool NodeManager::IsValidNid(nid_t nid) const {
  return nid != 0 && nid != superblock_info_.GetNodeIno() && nid != superblock_info_.GetMetaIno() &&
         CheckNidRange(nid);
}

zx::result<LockedPage> NodeManager::GetCurrentNatPage(nid_t nid) {
  if (!CheckNidRange(nid)) {
    return zx::error(ZX_ERR_OUT_OF_RANGE);
  }
  LockedPage out;
  pgoff_t index = CurrentNatAddr(nid);
  if (zx_status_t ret = fs_->GetMetaPage(index, &out); ret != ZX_OK) {
    return zx::error(ret);
  }
  return zx::ok(std::move(out));
}

zx::result<LockedPage> NodeManager::GetNextNatPage(nid_t nid) {
  if (!CheckNidRange(nid)) {
    return zx::error(ZX_ERR_OUT_OF_RANGE);
  }
  pgoff_t src_off = CurrentNatAddr(nid);
  pgoff_t dst_off = NextNatAddr(src_off);

  // get current nat block page with lock
  LockedPage src_page;
  if (zx_status_t ret = fs_->GetMetaPage(src_off, &src_page); ret != ZX_OK) {
    return zx::error(ret);
  }
  // Dirty src_page means that it is already the new target NAT page
  if (IsUpdatedNatPage(nid)) {
    return zx::ok(std::move(src_page));
  }

  LockedPage dst_page;
  fs_->GrabMetaPage(dst_off, &dst_page);

  dst_page->Write(src_page->GetAddress());
  dst_page.SetDirty();

  SetToNextNat(nid);

  return zx::ok(std::move(dst_page));
}

// Readahead NAT pages
void NodeManager::RaNatPages(nid_t nid) {
  for (int i = 0; i < kFreeNidPages; ++i, nid += kNatEntryPerBlock) {
    if (nid >= max_nid_) {
      nid = 0;
    }
    LockedPage page;
    pgoff_t index = CurrentNatAddr(nid);
    if (zx_status_t ret = fs_->GetMetaPage(index, &page); ret != ZX_OK) {
      continue;
    }
  }
}

NatEntry *NodeManager::LookupNatCache(nid_t n) {
  if (auto nat_entry = nat_cache_.find(n); nat_entry != nat_cache_.end()) {
    return &(*nat_entry);
  }
  return nullptr;
}

uint32_t NodeManager::GangLookupNatCache(uint32_t nr, NatEntry **out) {
  uint32_t ret = 0;
  for (auto &entry : nat_cache_) {
    out[ret] = &entry;
    if (++ret == nr)
      break;
  }
  return ret;
}

void NodeManager::DelFromNatCache(NatEntry &entry) {
  ZX_ASSERT_MSG(clean_nat_list_.erase(entry) != nullptr, "Cannot find NAT in list(nid = %u)",
                entry.GetNid());
  auto deleted = nat_cache_.erase(entry);
  ZX_ASSERT_MSG(deleted != nullptr, "Cannot find NAT in cache(nid = %u)", entry.GetNid());
  --nat_entries_count_;
}

bool NodeManager::IsCheckpointedNode(nid_t nid) {
  fs::SharedLock nat_lock(nat_tree_lock_);
  NatEntry *ne = LookupNatCache(nid);
  return !(ne && !ne->IsCheckpointed());
}

NatEntry *NodeManager::GrabNatEntry(nid_t nid) {
  auto new_entry = std::make_unique<NatEntry>();

  if (!new_entry)
    return nullptr;

  auto entry = new_entry.get();
  entry->SetNid(nid);

  clean_nat_list_.push_back(entry);
  nat_cache_.insert(std::move(new_entry));
  ++nat_entries_count_;
  return entry;
}

void NodeManager::CacheNatEntry(nid_t nid, RawNatEntry &raw_entry) {
  while (true) {
    std::lock_guard lock(nat_tree_lock_);
    NatEntry *entry = LookupNatCache(nid);
    if (!entry) {
      if (entry = GrabNatEntry(nid); !entry) {
        continue;
      }
      entry->SetBlockAddress(raw_entry.block_addr);
      entry->SetIno(raw_entry.ino);
      entry->SetVersion(raw_entry.version);
      entry->SetCheckpointed();
    }
    break;
  }
}

void NodeManager::SetNodeAddr(NodeInfo &ni, block_t new_blkaddr) {
  while (true) {
    std::lock_guard nat_lock(nat_tree_lock_);
    NatEntry *entry = LookupNatCache(ni.nid);
    if (!entry) {
      entry = GrabNatEntry(ni.nid);
      if (!entry) {
        continue;
      }
      entry->SetNodeInfo(ni);
      entry->SetCheckpointed();
      ZX_ASSERT(ni.blk_addr != kNewAddr);
    } else if (new_blkaddr == kNewAddr) {
      // when nid is reallocated,
      // previous nat entry can be remained in nat cache.
      // So, reinitialize it with new information.
      entry->SetNodeInfo(ni);
      ZX_ASSERT(ni.blk_addr == kNullAddr);
    }

    if (new_blkaddr == kNewAddr) {
      entry->ClearCheckpointed();
    }

    // validity check
    ZX_ASSERT(!(entry->GetBlockAddress() != ni.blk_addr));
    ZX_ASSERT(!(entry->GetBlockAddress() == kNullAddr && new_blkaddr == kNullAddr));
    ZX_ASSERT(!(entry->GetBlockAddress() == kNewAddr && new_blkaddr == kNewAddr));
    ZX_ASSERT(!(entry->GetBlockAddress() != kNewAddr && entry->GetBlockAddress() != kNullAddr &&
                new_blkaddr == kNewAddr));

    // increament version no as node is removed
    if (entry->GetBlockAddress() != kNewAddr && new_blkaddr == kNullAddr) {
      entry->SetVersion(entry->GetVersion() + 1);
    }

    // change address
    entry->SetBlockAddress(new_blkaddr);
    SetNatCacheDirty(*entry);
    break;
  }
}

int NodeManager::TryToFreeNats(int nr_shrink) {
  if (nat_entries_count_ < 2 * kNmWoutThreshold)
    return 0;

  std::lock_guard nat_lock(nat_tree_lock_);
  while (nr_shrink && !clean_nat_list_.is_empty()) {
    NatEntry *cache_entry = &clean_nat_list_.front();
    DelFromNatCache(*cache_entry);
    --nr_shrink;
  }
  return nr_shrink;
}

zx_status_t NodeManager::GetNodeInfo(nid_t nid, NodeInfo &out) {
  if (!IsValidNid(nid)) {
    return ZX_ERR_OUT_OF_RANGE;
  }
  nid_t start_nid = StartNid(nid);
  RawNatEntry ne;
  int i;
  out.nid = nid;
  {
    // Check nat cache
    fs::SharedLock nat_lock(nat_tree_lock_);
    NatEntry *entry = LookupNatCache(nid);
    if (entry) {
      out.ino = entry->GetIno();
      out.blk_addr = entry->GetBlockAddress();
      out.version = entry->GetVersion();
      return ZX_OK;
    }
  }

  fs_->GetSegmentManager().GetSummaryBlock(CursegType::kCursegHotData, [&](SummaryBlock &sum) {
    // Check current segment summary
    i = LookupJournalInCursum(sum, JournalType::kNatJournal, nid, 0);
    if (i >= 0) {
      ne = NatInJournal(sum, i);
      NodeInfoFromRawNat(out, ne);
    }
    return ZX_OK;
  });
  if (i < 0) {
    // Fill NodeInfo from nat page
    zx::result page = GetCurrentNatPage(start_nid);
    if (page.is_error()) {
      return page.error_value();
    }
    NatBlock *nat_blk = page->GetAddress<NatBlock>();
    ne = nat_blk->entries[nid - start_nid];

    NodeInfoFromRawNat(out, ne);
  }
  CacheNatEntry(nid, ne);
  return ZX_OK;
}

static bool IsValidChildNode(const NodePage &child, nid_t ino, size_t expected_ofs, bool is_leaf) {
  return !child.IsInode() && child.InoOfNode() == ino && child.OfsOfNode() == expected_ofs &&
         child.IsDnode() == is_leaf;
}

zx::result<LockedPage> NodeManager::FindLockedDnodePage(NodePath &path) {
  const size_t level = path.depth;
  const size_t (&offset)[kMaxNodeBlockLevel] = path.offset_in_node;
  const size_t (&noffset)[kMaxNodeBlockLevel] = path.node_offset;
  std::array<nid_t, kMaxNodeDepth> visited = {path.ino};
  LockedPage node_page;
  if (zx_status_t err = GetNodePage(path.ino, &node_page); err != ZX_OK) {
    return zx::error(err);
  }
  if (!node_page.GetPage<NodePage>().IsInode()) {
    return zx::error(ZX_ERR_NOT_FOUND);
  }

  for (size_t i = 0; i < level; ++i) {
    zx::result page = GetNextNodePage(std::move(node_page), offset[i]);
    if (page.is_error()) {
      return page.take_error();
    }
    const NodePage &child = (*page).GetPage<NodePage>();
    const nid_t child_nid = child.NidOfNode();
    if (std::find(visited.begin(), visited.begin() + i + 1, child_nid) != visited.begin() + i + 1 ||
        !IsValidChildNode(child, path.ino, noffset[i + 1], i == level - 1)) {
      return zx::error(ZX_ERR_NOT_FOUND);
    }
    visited[i + 1] = child_nid;
    node_page = std::move(*page);
  }
  return zx::ok(std::move(node_page));
}

zx::result<LockedPage> NodeManager::GetLockedDnodePage(NodePath &node_path, bool is_dir) {
  size_t level = node_path.depth;
  const size_t (&offset)[kMaxNodeBlockLevel] = node_path.offset_in_node;
  const size_t (&noffset)[kMaxNodeBlockLevel] = node_path.node_offset;
  std::array<nid_t, kMaxNodeDepth> visited = {node_path.ino};

  LockedPage node_page;
  if (zx_status_t err = GetNodePage(node_path.ino, &node_page); err != ZX_OK) {
    return zx::error(err);
  }
  // Ensure the root of the node path is an Inode.
  if (!node_page.GetPage<NodePage>().IsInode()) {
    return zx::error(ZX_ERR_NOT_FOUND);
  }
  LockedPage parent = std::move(node_page);
  for (size_t i = 0; i < level; ++i) {
    nid_t nid = parent.GetPage<NodePage>().GetNid(offset[i]);
    if (!nid) {
      // Pre-allocate all remaining levels before linking into |parent| so that a
      // failure at a deeper level leaves no dangling NIDs or orphaned dirty pages.
      std::vector<LockedPage> new_pages;
      new_pages.reserve(level - i);
      auto rollback = fit::defer([&] {
        for (auto &new_page : new_pages) {
          const nid_t new_nid = new_page.GetPage<NodePage>().NidOfNode();
          TruncateNode(new_nid);
          new_page.WaitOnWriteback();
          new_page.Invalidate();
          new_page.reset();
          AddFreeNid(new_nid);
        }
      });

      for (size_t j = i; j < level; ++j) {
        zx::result allocated = AllocNid();
        if (allocated.is_error()) {
          return allocated.take_error();
        }
        const nid_t new_nid = *allocated;
        zx::result page = NewNodePage(node_path.ino, new_nid, is_dir, noffset[j + 1]);
        if (page.is_error()) {
          if (page.error_value() != ZX_ERR_IO_DATA_INTEGRITY) {
            AddFreeNid(new_nid);
          }
          return page.take_error();
        }
        new_pages.push_back(std::move(*page));
      }

      rollback.cancel();
      parent.WaitOnWriteback();
      parent.GetPage<NodePage>().SetNid(offset[i], new_pages[0].GetPage<NodePage>().NidOfNode());
      parent.SetDirty();
      for (size_t k = 0; k + 1 < new_pages.size(); ++k) {
        new_pages[k].WaitOnWriteback();
        new_pages[k].GetPage<NodePage>().SetNid(offset[i + k + 1],
                                                new_pages[k + 1].GetPage<NodePage>().NidOfNode());
        new_pages[k].SetDirty();
      }
      node_path.num_new_nodes += static_cast<block_t>(new_pages.size());
      return zx::ok(std::move(new_pages.back()));
    }

    if (std::find(visited.begin(), visited.begin() + i + 1, nid) != visited.begin() + i + 1) {
      return zx::error(ZX_ERR_NOT_FOUND);
    }
    zx::result page = GetNextNodePage(std::move(parent), offset[i]);
    if (page.is_error()) {
      return page.take_error();
    }
    if (!IsValidChildNode((*page).GetPage<NodePage>(), node_path.ino, noffset[i + 1],
                          i == level - 1)) {
      return zx::error(ZX_ERR_NOT_FOUND);
    }
    visited[i + 1] = nid;
    parent = std::move(*page);
  }
  return zx::ok(std::move(parent));
}

void NodeManager::TruncateNode(nid_t nid) {
  NodeInfo ni;
  if (zx_status_t ret = GetNodeInfo(nid, ni); ret != ZX_OK) {
    FX_LOGS(WARNING) << "Failed to get node info for nid " << nid << ": "
                     << zx_status_get_string(ret);
    superblock_info_.SetCpFlags(CpFlag::kCpErrorFlag);
    return;
  }
  if (ni.blk_addr == kNullAddr) {
    FX_LOGS(WARNING) << "Attempting to truncate already-free node " << nid;
    superblock_info_.SetCpFlags(CpFlag::kCpErrorFlag);
    return;
  }

  if (ni.blk_addr != kNewAddr) {
    if (fs_->GetSegmentManager().IsValidMainBlockAddress(ni.blk_addr)) {
      fs_->GetSegmentManager().InvalidateBlocks(ni.blk_addr);
    } else {
      FX_LOGS(WARNING) << "Node " << nid << " has invalid block address " << ni.blk_addr;
      superblock_info_.SetCpFlags(CpFlag::kCpErrorFlag);
    }
  }
  // Deallocate node address
  if (!superblock_info_.TryDecValidNodeCount(1)) {
    FX_LOGS(WARNING) << "Invalid node/block count while truncating node " << nid;
    superblock_info_.SetCpFlags(CpFlag::kCpErrorFlag);
  }
  SetNodeAddr(ni, kNullAddr);
  superblock_info_.SetDirty();
}

zx::result<LockedPage> NodeManager::NewNodePage(nid_t ino, nid_t nid, bool is_dir, size_t ofs) {
  NodeInfo old_ni, new_ni;
  if (zx_status_t ret = GetNodeInfo(nid, old_ni); ret != ZX_OK) {
    return zx::error(ret);
  }
  if (old_ni.blk_addr != kNullAddr) {
    return zx::error(ZX_ERR_IO_DATA_INTEGRITY);
  }

  LockedPage page;
  if (zx_status_t ret = fs_->GetNodeVnode().GrabLockedPage(nid, &page); ret != ZX_OK) {
    return zx::error(ZX_ERR_NO_MEMORY);
  }

  if (!superblock_info_.TryReserveNodeSpace(/*is_inode=*/ino == nid)) {
    page->ClearUptodate();
    fs_->GetInspectTree().OnOutOfSpace();
    return zx::error(ZX_ERR_NO_SPACE);
  }

  page->SetUptodate();
  page.Zero();
  page.GetPage<NodePage>().FillNodeFooter(nid, ino, ofs);

  // Reinitialize old_ni with new node page
  new_ni = old_ni;
  new_ni.ino = ino;

  SetNodeAddr(new_ni, kNewAddr);
  page.SetDirty();
  page.GetPage<NodePage>().SetColdNode(is_dir);

  return zx::ok(std::move(page));
}

// A node block records in its footer which node it is and which inode owns it. Nothing else
// checks those against the NAT entry the block was found through, yet NodePage decides how to
// read the block from them: IsInode() compares the two, and the address and nid accessors pick
// which arm of the union to use from that answer. Comparing them here keeps a block whose
// footer disagrees with how it was reached away from all of it. FsckWorker applies the same
// rule offline.
static zx::result<> VerifyNodeFooter(const NodeInfo &ni, NodePage &page) {
  if (ni.nid != page.NidOfNode() || ni.ino != page.InoOfNode()) {
    FX_LOGS(WARNING) << "node " << ni.nid << " owned by inode " << ni.ino << " carries footer nid "
                     << page.NidOfNode() << " ino " << page.InoOfNode();
    return zx::error(ZX_ERR_IO_DATA_INTEGRITY);
  }
  return zx::ok();
}

zx::result<NodeInfo> NodeManager::GetValidatedNodeInfo(nid_t nid, const LockedPage &page) {
  NodeInfo ni;
  if (zx_status_t ret = GetNodeInfo(nid, ni); ret != ZX_OK) {
    return zx::error(ret);
  }
  if (ni.blk_addr == kNullAddr) {
    return zx::ok(ni);
  }
  if (ni.blk_addr != kNewAddr && !fs_->GetSegmentManager().IsValidMainBlockAddress(ni.blk_addr)) {
    return zx::error(ZX_ERR_OUT_OF_RANGE);
  }
  if (!page->IsUptodate() && ni.blk_addr == kNewAddr) {
    return zx::error(ZX_ERR_IO_DATA_INTEGRITY);
  }
  return zx::ok(ni);
}

zx::result<std::vector<LockedPage>> NodeManager::GetNodePages(const std::vector<nid_t> &nids) {
  if (nids.empty()) {
    return zx::ok(std::vector<LockedPage>{});
  }
  const nid_t primary_nid = nids[0];
  if (!IsValidNid(primary_nid)) {
    return zx::error(ZX_ERR_OUT_OF_RANGE);
  }

  // Fast path: handle primary_nid under a single page lock when up-to-date, kNullAddr, or sole NID.
  {
    LockedPage primary_page;
    if (zx_status_t ret = fs_->GetNodeVnode().GrabLockedPage(primary_nid, &primary_page);
        ret != ZX_OK) {
      return zx::error(ret);
    }
    zx::result primary_ni = GetValidatedNodeInfo(primary_nid, primary_page);
    if (primary_ni.is_error()) {
      return primary_ni.take_error();
    }
    const bool is_null = primary_ni->blk_addr == kNullAddr;
    if (is_null || primary_page->IsUptodate() || nids.size() == 1) {
      if (is_null) {
        primary_page->ClearUptodate();
      } else {
        if (!primary_page->IsUptodate()) {
          if (auto status = fs_->MakeReadOperation(primary_page, primary_ni->blk_addr);
              status.is_error()) {
            FX_LOGS(ERROR) << "failed to read node page. " << status.status_string();
            return status.take_error();
          }
        }
        if (auto ret = VerifyNodeFooter(*primary_ni, primary_page.GetPage<NodePage>());
            ret.is_error()) {
          return ret.take_error();
        }
      }
      std::vector<LockedPage> result;
      result.push_back(std::move(primary_page));
      return zx::ok(std::move(result));
    }
  }

  // Deduplicate and sort NIDs ascending to prevent self-deadlock and AB-BA lock-order inversion.
  std::vector<nid_t> batch_nids = {primary_nid};
  for (size_t i = 1; i < nids.size(); ++i) {
    if (nids[i] != primary_nid && IsValidNid(nids[i])) {
      batch_nids.push_back(nids[i]);
    }
  }
  std::sort(batch_nids.begin(), batch_nids.end());
  batch_nids.erase(std::unique(batch_nids.begin(), batch_nids.end()), batch_nids.end());

  std::vector<LockedPage> pages;
  std::vector<block_t> addrs;
  std::vector<NodeInfo> infos;
  size_t primary_idx = 0;
  for (const nid_t nid : batch_nids) {
    const bool is_primary = nid == primary_nid;
    LockedPage page;
    if (zx_status_t ret = fs_->GetNodeVnode().GrabLockedPage(nid, &page); ret != ZX_OK) {
      if (is_primary) {
        return zx::error(ret);
      }
      continue;
    }
    if (!is_primary && page->IsUptodate()) {
      continue;
    }
    zx::result ni = GetValidatedNodeInfo(nid, page);
    if (ni.is_error()) {
      if (is_primary) {
        return ni.take_error();
      }
      continue;
    }
    if (ni->blk_addr == kNullAddr) {
      if (!is_primary) {
        continue;
      }
      page->ClearUptodate();
    }
    if (is_primary) {
      primary_idx = pages.size();
    }
    addrs.push_back(page->IsUptodate() ? kNullAddr : ni->blk_addr);
    infos.push_back(*ni);
    pages.push_back(std::move(page));
  }

  if (!pages[primary_idx]->IsUptodate() && addrs[primary_idx] != kNullAddr) {
    if (auto status = fs_->MakeReadOperations(pages, addrs); status.is_error()) {
      FX_LOGS(ERROR) << "failed to read node pages. " << status.status_string();
      return status.take_error();
    }
  }

  for (size_t i = 0; i < pages.size(); ++i) {
    if (!pages[i]->IsUptodate()) {
      continue;
    }
    if (auto ret = VerifyNodeFooter(infos[i], pages[i].GetPage<NodePage>()); ret.is_error()) {
      if (i == primary_idx) {
        return ret.take_error();
      }
      if (!pages[i]->IsDirty()) {
        pages[i]->ClearUptodate();
      }
    }
  }

  if (primary_idx != 0) {
    std::swap(pages[0], pages[primary_idx]);
  }
  return zx::ok(std::move(pages));
}

zx_status_t NodeManager::GetNodePage(nid_t nid, LockedPage *out) {
  if (!IsValidNid(nid)) {
    return ZX_ERR_OUT_OF_RANGE;
  }
  LockedPage page;
  if (zx_status_t ret = fs_->GetNodeVnode().GrabLockedPage(nid, &page); ret != ZX_OK) {
    return ret;
  }
  zx::result ni = GetValidatedNodeInfo(nid, page);
  if (ni.is_error()) {
    return ni.error_value();
  }
  if (ni->blk_addr == kNullAddr) {
    return ZX_ERR_NOT_FOUND;
  }
  if (!page->IsUptodate()) {
    auto status = fs_->MakeReadOperation(page, ni->blk_addr);
    if (status.is_error()) {
      return status.error_value();
    }
  }

  if (auto ret = VerifyNodeFooter(*ni, page.GetPage<NodePage>()); ret.is_error()) {
    return ret.error_value();
  }
  *out = std::move(page);
  return ZX_OK;
}

zx::result<LockedPage> NodeManager::GetNextNodePage(LockedPage node_page, size_t start) {
  NodePage &parent = node_page.GetPage<NodePage>();
  const nid_t parent_nid = parent.NidOfNode();
  const nid_t parent_ino = parent.InoOfNode();
  size_t max_offset = kNidsPerBlock;
  if (parent.IsInode()) {
    max_offset = kNodeDir1Block + kNidsPerInode;
  }
  if (start >= max_offset) {
    return zx::error(ZX_ERR_NOT_FOUND);
  }
  std::vector<nid_t> nids;
  for (size_t i = start; i < max_offset && nids.size() < kDefaultNodeReadSize; ++i) {
    nid_t nid = parent.GetNid(i);
    if (!nid || nid == parent_nid) {
      if (i == start) {
        return zx::error(ZX_ERR_NOT_FOUND);
      }
      continue;
    }
    if (i > start && !IsValidNid(nid)) {
      continue;
    }
    nids.push_back(nid);
  }
  // Release parent before locking child/readahead pages to avoid self-deadlock on cycles
  // and AB-BA lock-order inversion with concurrent GetNodePages() callers.
  node_page.reset();
  ZX_DEBUG_ASSERT(!nids.empty());
  zx::result pages = GetNodePages(nids);
  if (pages.is_error()) {
    return pages.take_error();
  }
  if (!(*pages)[0]->IsUptodate() || (*pages)[0].GetPage<NodePage>().InoOfNode() != parent_ino) {
    return zx::error(ZX_ERR_NOT_FOUND);
  }
  return zx::ok(std::move((*pages)[0]));
}

pgoff_t NodeManager::FsyncNodePages(nid_t ino) {
  // We don't release clean pages on fsync().
  WritebackOperation op = {.bSync = true};
  op.if_page = [ino](fbl::RefPtr<Page> page) {
    auto node_page = fbl::RefPtr<NodePage>::Downcast(std::move(page));
    if (node_page->IsDirty() && node_page->InoOfNode() == ino && node_page->IsDnode() &&
        node_page->IsColdNode()) {
      return ZX_OK;
    }
    return ZX_ERR_NEXT;
  };
  op.page_cb = [ino, this](fbl::RefPtr<Page> page, bool is_last_dnode) {
    auto node_page = fbl::RefPtr<NodePage>::Downcast(std::move(page));
    node_page->SetFsyncMark(false);
    if (node_page->IsInode()) {
      node_page->SetDentryMark(!IsCheckpointedNode(ino));
    }
    if (is_last_dnode) {
      node_page->SetFsyncMark(true);
      node_page->SetSync();
    }
    return ZX_OK;
  };
  return fs_->GetNodeVnode().Writeback(op);
}

zx::result<> NodeManager::LookupFreeNidList(nid_t n) {
  if (auto iter = free_nid_tree_.find(n); iter != free_nid_tree_.end()) {
    return zx::ok();
  }
  return zx::error(ZX_ERR_NOT_FOUND);
}

int NodeManager::AddFreeNid(nid_t nid) {
  if (!IsValidNid(nid) || nid == superblock_info_.GetRootIno()) {
    return 0;
  }
  std::lock_guard free_nid_lock(free_nid_tree_lock_);
  // We have enough free nids.
  if (free_nid_tree_.size() > 2 * kMaxFreeNids) {
    return 0;
  }
  int ret = 0;
  if (const auto [iter, inserted] = free_nid_tree_.insert(nid); inserted) {
    ++ret;
  }
  return ret;
}

void NodeManager::RemoveFreeNid(nid_t nid) {
  std::lock_guard free_nid_lock(free_nid_tree_lock_);
  RemoveFreeNidUnsafe(nid);
}

void NodeManager::RemoveFreeNidUnsafe(nid_t nid) {
  if (zx::result status = LookupFreeNidList(nid); status.is_ok()) {
    free_nid_tree_.erase(nid);
  }
}

int NodeManager::ScanNatPage(Page &nat_page, nid_t start_nid) {
  NatBlock *nat_blk = nat_page.GetAddress<NatBlock>();
  block_t blk_addr;
  int free_nids = 0;

  // 0 nid should not be used
  if (start_nid == 0) {
    ++start_nid;
  }

  for (uint32_t i = start_nid % kNatEntryPerBlock; i < kNatEntryPerBlock && start_nid < max_nid_;
       ++i, ++start_nid) {
    blk_addr = nat_blk->entries[i].block_addr;
    if (blk_addr == kNewAddr) {
      FX_LOGS(WARNING) << "Corrupted NAT entry with kNewAddr for nid " << start_nid;
      superblock_info_.SetCpFlags(CpFlag::kCpErrorFlag);
      continue;
    }
    if (blk_addr == kNullAddr) {
      free_nids += AddFreeNid(start_nid);
    }
  }
  return free_nids;
}

zx_status_t NodeManager::BuildFreeNids() {
  if (max_nid_ == 0) {
    return ZX_ERR_BAD_STATE;
  }
  zx_status_t scan_status = ZX_OK;
  {
    std::lock_guard lock(build_lock_);
    nid_t nid = next_scan_nid_;
    if (nid >= max_nid_) {
      nid = 0;
    }
    nid_t init_scan_nid = nid;
    bool is_cycled = false;
    uint64_t free_nids = 0;

    RaNatPages(nid);
    while (true) {
      zx::result page = GetCurrentNatPage(nid);
      if (page.is_error()) {
        scan_status = page.error_value();
        break;
      }
      free_nids += ScanNatPage(**page, nid);

      nid += (kNatEntryPerBlock - (nid % kNatEntryPerBlock));
      if (nid >= max_nid_) {
        nid = 0;
        is_cycled = true;
      }
      // If we already have enough nids or check every nid, stop it.
      if (free_nids > kMaxFreeNids || (is_cycled && init_scan_nid <= nid)) {
        break;
      }
    }
    next_scan_nid_ = nid;
  }

  // find free nids from current sum_pages
  fs_->GetSegmentManager().GetSummaryBlock(CursegType::kCursegHotData, [&](SummaryBlock &sum) {
    if (!sum.HasValidNatJournal()) {
      FX_LOGS(WARNING) << "Invalid NAT journal entry count " << NatsInCursum(sum);
      superblock_info_.SetCpFlags(CpFlag::kCpErrorFlag);
      return ZX_OK;
    }
    int n_nats = NatsInCursum(sum);
    for (int i = 0; i < n_nats; ++i) {
      block_t addr = NatInJournal(sum, i).block_addr;
      nid_t nid = NidInJournal(sum, i);
      if (!IsValidNid(nid)) {
        FX_LOGS(WARNING) << "Invalid nid " << nid << " in NAT journal";
        superblock_info_.SetCpFlags(CpFlag::kCpErrorFlag);
        continue;
      }
      if (addr == kNullAddr) {
        AddFreeNid(nid);
      } else {
        RemoveFreeNid(nid);
      }
    }
    return ZX_OK;
  });

  // remove the free nids from current allocated nids
  std::lock_guard lock(free_nid_tree_lock_);
  for (auto iter = free_nid_tree_.begin(); iter != free_nid_tree_.end();) {
    fs::SharedLock nat_lock(nat_tree_lock_);
    NatEntry *entry = LookupNatCache(*iter);
    if (entry && entry->GetBlockAddress() != kNullAddr) {
      iter = free_nid_tree_.erase(iter);
    } else {
      ++iter;
    }
  }
  return scan_status;
}

// If this function returns success, caller can obtain a new nid.
// The returned nid could be used as ino as well as nid when an inode is created.
zx::result<nid_t> NodeManager::AllocNid() {
  while (true) {
    {
      std::lock_guard lock(free_nid_tree_lock_);
      if (!free_nid_tree_.empty()) {
        auto free_nid = free_nid_tree_.begin();
        nid_t nid = *free_nid;
        free_nid_tree_.erase(free_nid);
        return zx::ok(nid);
      }
    }
    // scan NAT in order to build free nid tree
    if (zx_status_t err = BuildFreeNids(); err != ZX_OK) {
      return zx::error(err);
    }
    if (!GetFreeNidCount()) {
      fs_->GetInspectTree().OnOutOfSpace();
      return zx::error(ZX_ERR_NO_SPACE);
    }
  }
}

zx_status_t NodeManager::RecoverInodePage(NodePage &page) {
  nid_t ino = page.InoOfNode();
  if (ino < superblock_info_.GetRootIno() || !IsValidNid(ino)) {
    return ZX_ERR_IO_DATA_INTEGRITY;
  }

  NodeInfo old_node_info, new_node_info;
  if (zx_status_t ret = GetNodeInfo(ino, old_node_info); ret != ZX_OK) {
    return ret;
  }
  if (old_node_info.blk_addr != kNullAddr) {
    return ZX_ERR_IO_DATA_INTEGRITY;
  }

  LockedPage ipage;
  if (zx_status_t ret = fs_->GetNodeVnode().GrabLockedPage(ino, &ipage); ret != ZX_OK) {
    return ret;
  }

  if (!superblock_info_.TryReserveNodeSpace(/*is_inode=*/true)) {
    return ZX_ERR_NO_SPACE;
  }

  // Should not use this inode from free nid tree
  RemoveFreeNid(ino);

  ipage.Zero();
  ipage.GetPage<NodePage>().FillNodeFooter(ino, ino, 0);
  ipage->Write(page.GetAddress(), 0, offsetof(Inode, i_ext));
  ipage->SetUptodate();

  Inode &inode = ipage->GetAddress<Node>()->i;
  inode.i_size = 0;
  inode.i_blocks = 1;
  inode.i_links = 1;
  inode.i_xattr_nid = 0;

  new_node_info = old_node_info;
  new_node_info.ino = ino;

  SetNodeAddr(new_node_info, kNewAddr);
  ipage.SetDirty();
  return ZX_OK;
}

bool NodeManager::FlushNatsInJournal() {
  bool flushed = false;
  fs_->GetSegmentManager().SetSummaryBlock(CursegType::kCursegHotData, [&](SummaryBlock &sum) {
    if (!sum.HasValidNatJournal()) {
      FX_LOGS(WARNING) << "Invalid NAT journal entry count " << NatsInCursum(sum);
      superblock_info_.SetCpFlags(CpFlag::kCpErrorFlag);
      return ZX_OK;
    }
    int n_nats = NatsInCursum(sum);
    {
      fs::SharedLock nat_lock(nat_tree_lock_);
      size_t dirty_nat_cnt = dirty_nat_list_.size_slow();
      if ((n_nats + dirty_nat_cnt) <= kNatJournalEntries) {
        return ZX_OK;
      }
    }

    for (int i = 0; i < n_nats; ++i) {
      NatEntry *cache_entry = nullptr;
      RawNatEntry raw_entry = NatInJournal(sum, i);
      nid_t nid = NidInJournal(sum, i);
      if (!IsValidNid(nid)) {
        FX_LOGS(WARNING) << "Skipping invalid nid " << nid << " in NAT journal";
        superblock_info_.SetCpFlags(CpFlag::kCpErrorFlag);
        continue;
      }

      while (!cache_entry) {
        std::lock_guard nat_lock(nat_tree_lock_);
        cache_entry = LookupNatCache(nid);
        if (cache_entry) {
          SetNatCacheDirty(*cache_entry);
        } else {
          cache_entry = GrabNatEntry(nid);
          if (!cache_entry) {
            continue;
          }
          cache_entry->SetBlockAddress(raw_entry.block_addr);
          cache_entry->SetIno(raw_entry.ino);
          cache_entry->SetVersion(raw_entry.version);
          SetNatCacheDirty(*cache_entry);
        }
      }
    }
    UpdateNatsInCursum(sum, -n_nats);
    flushed = true;
    return ZX_OK;
  });
  return flushed;
}

// This function is called during the checkpointing process.
zx_status_t NodeManager::FlushNatEntries() {
  LockedPage page;
  NatBlock *nat_blk = nullptr;
  nid_t start_nid = 0, end_nid = 0;
  bool flushed;

  flushed = FlushNatsInJournal();

  // 1) flush dirty nat caches
  zx_status_t status =
      fs_->GetSegmentManager().SetSummaryBlock(CursegType::kCursegHotData, [&](SummaryBlock &sum) {
        std::lock_guard nat_lock(nat_tree_lock_);
        for (auto iter = dirty_nat_list_.begin(); iter != dirty_nat_list_.end();) {
          nid_t nid;
          RawNatEntry raw_ne;
          int offset = -1;
          [[maybe_unused]] block_t old_blkaddr, new_blkaddr;

          // During each iteration, |iter| can be removed from |dirty_nat_list_|.
          // Therefore, make a copy of |iter| and move to the next element before futher operations.
          NatEntry *cache_entry = iter.CopyPointer();
          ++iter;

          nid = cache_entry->GetNid();
          if (!IsValidNid(nid)) {
            FX_LOGS(WARNING) << "Dropping invalid dirty NAT entry for nid " << nid;
            superblock_info_.SetCpFlags(CpFlag::kCpErrorFlag);
            ClearNatCacheDirty(*cache_entry);
            DelFromNatCache(*cache_entry);
            continue;
          }

          if (cache_entry->GetBlockAddress() == kNewAddr)
            continue;

          if (!flushed && !superblock_info_.TestCpFlags(CpFlag::kCpErrorFlag)) {
            // if there is room for nat enries in curseg->sumpage
            offset = LookupJournalInCursum(sum, JournalType::kNatJournal, nid, 1);
          }

          if (offset >= 0) {  // flush to journal
            raw_ne = NatInJournal(sum, offset);
            old_blkaddr = raw_ne.block_addr;
          } else {  // flush to NAT block
            if (!page || (start_nid > nid || nid > end_nid)) {
              if (page) {
                page.SetDirty();
                page.reset();
              }
              start_nid = StartNid(nid);
              end_nid = start_nid + kNatEntryPerBlock - 1;

              // get nat block with dirty flag, increased reference
              // count, mapped and lock
              zx::result next = GetNextNatPage(start_nid);
              if (next.is_error()) {
                return next.error_value();
              }
              page = std::move(*next);
              nat_blk = page->GetAddress<NatBlock>();
            }

            ZX_ASSERT(nat_blk);
            raw_ne = nat_blk->entries[nid - start_nid];
            old_blkaddr = raw_ne.block_addr;
          }

          new_blkaddr = cache_entry->GetBlockAddress();

          raw_ne.ino = cache_entry->GetIno();
          raw_ne.block_addr = new_blkaddr;
          raw_ne.version = cache_entry->GetVersion();

          if (offset < 0) {
            nat_blk->entries[nid - start_nid] = raw_ne;
          } else {
            SetNatInJournal(sum, offset, raw_ne);
            SetNidInJournal(sum, offset, nid);
          }

          if (cache_entry->GetBlockAddress() == kNullAddr) {
            DelFromNatCache(*cache_entry);
            // We can reuse this freed nid at this point
            AddFreeNid(nid);
          } else {
            ClearNatCacheDirty(*cache_entry);
            cache_entry->SetCheckpointed();
          }
        }
        return ZX_OK;
      });

  if (status != ZX_OK) {
    return status;
  }

  // Write out last modified NAT block
  if (page != nullptr) {
    page.SetDirty();
  }

  // 2) shrink nat caches if necessary
  TryToFreeNats(safemath::checked_cast<int>(nat_entries_count_) -
                safemath::checked_cast<int>(kNmWoutThreshold));
  return ZX_OK;
}

zx_status_t NodeManager::InitNodeManager() {
  const Superblock &sb = superblock_info_.GetSuperblock();

  // segment_count_nat includes pair segment so divide by 2
  const uint64_t nat_segs = sb.segment_count_nat.get() / 2;
  const uint64_t nat_blocks = nat_segs << sb.log_blocks_per_seg.get();
  const uint64_t total_nat_blocks = uint64_t{sb.segment_count_nat.get()}
                                    << sb.log_blocks_per_seg.get();
  auto nat_end = safemath::CheckAdd<uint64_t>(sb.nat_blkaddr.get(), total_nat_blocks);
  if (!nat_end.IsValid() || (fs_ != nullptr && nat_end.ValueOrDie() > fs_->GetBc().Maxblk())) {
    return ZX_ERR_BAD_STATE;
  }

  nat_blkaddr_ = sb.nat_blkaddr;
  max_nid_ = safemath::checked_cast<nid_t>(
      safemath::CheckMul<uint64_t>(kNatEntryPerBlock, nat_blocks).ValueOrDie());
  {
    std::lock_guard lock(build_lock_);
    next_scan_nid_ = superblock_info_.GetCheckpoint().next_free_nid;
  }

  nat_bitmap_size_ = superblock_info_.GetNatBitmapSize();
  nat_bitmap_.Reset(GetBitSize(nat_bitmap_size_));
  nat_prev_bitmap_.Reset(GetBitSize(nat_bitmap_size_));

  // copy version bitmap
  uint8_t *version_bitmap = superblock_info_.GetNatBitmap();
  CloneBits(nat_bitmap_, version_bitmap, 0, GetBitSize(nat_bitmap_size_));
  CloneBits(nat_prev_bitmap_, version_bitmap, 0, GetBitSize(nat_bitmap_size_));
  return ZX_OK;
}

zx_status_t NodeManager::BuildNodeManager() {
  if (zx_status_t err = InitNodeManager(); err != ZX_OK) {
    return err;
  }

  return BuildFreeNids();
}

NodeManager::~NodeManager() {
  NatEntry *natvec[kNatvecSize];
  uint32_t found;

  {
    // destroy free nid tree
    std::lock_guard free_nid_lock(free_nid_tree_lock_);
    free_nid_tree_.clear();
  }

  {
    // destroy nat cache
    std::lock_guard nat_lock(nat_tree_lock_);
    while ((found = GangLookupNatCache(kNatvecSize, natvec))) {
      for (uint32_t idx = 0; idx < found; ++idx) {
        NatEntry *e = natvec[idx];
        DelFromNatCache(*e);
      }
    }
    ZX_ASSERT(!nat_entries_count_);
    ZX_ASSERT(clean_nat_list_.is_empty());
    ZX_ASSERT(dirty_nat_list_.is_empty());
    ZX_ASSERT(nat_cache_.is_empty());
  }
}

}  // namespace f2fs
