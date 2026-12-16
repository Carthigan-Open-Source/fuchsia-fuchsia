// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <unordered_set>

#include <gtest/gtest.h>

#include "src/storage/f2fs/f2fs.h"
#include "src/storage/f2fs/test/unit/test_env.h"
#include "src/storage/lib/block_client/cpp/fake_block_device.h"
#include "unit_lib.h"

namespace f2fs {
namespace {

// It looks up |name| in |dir| and opens it. It gives nullptr when |dir| does not have |name|.
fbl::RefPtr<fs::Vnode> LookupAndOpen(Dir &dir, std::string_view name) {
  fbl::RefPtr<fs::Vnode> vnode;
  if (dir.Lookup(name, &vnode) != ZX_OK) {
    return nullptr;
  }
  EXPECT_EQ(vnode->Open(nullptr), ZX_OK);
  return vnode;
}

class VnodeCacheTest : public F2fsTest {
 protected:
  VnodeCacheTest() : F2fsTest(TestEnvOptions{}.SetMountOption(MountOption::kInlineDentry, 0)) {}

  // It creates the directory here, so that the test stops when the directory is not created.
  void SetUp() override {
    dir_ = root().CreateDir("dir");
    ASSERT_TRUE(dir_);
  }

  Dir &dir() {
    ZX_ASSERT(dir_);
    return *dir_;
  }

  uint32_t GetCachedVnodeCount() {
    uint32_t cached_vnode_count = 0;
    fs().GetVCache().ForAllVnodes([&cached_vnode_count](fbl::RefPtr<VnodeF2fs> &vnode) {
      ++cached_vnode_count;
      return ZX_OK;
    });
    return cached_vnode_count;
  }

  uint32_t GetDirtyVnodeCount() {
    uint32_t dirty_vnode_count = 0;
    fs().GetVCache().ForDirtyVnodesIf(
        [&dirty_vnode_count](fbl::RefPtr<VnodeF2fs> &vnode) {
          ++dirty_vnode_count;
          return ZX_OK;
        },
        nullptr);
    return dirty_vnode_count;
  }

  TestDir dir_;
};

TEST_F(VnodeCacheTest, Basic) {
  Dir *test_dir_ptr = &dir();

  std::unordered_set<std::string> child_set = {"a", "b", "c", "d", "e"};
  std::vector<ino_t> child_ino_set(0);
  std::vector<std::string> deleted_child_set(0);

  // create a, b, c, d, e in test
  for (auto iter : child_set) {
    dir_.CreateChild(S_IFDIR, iter);
  }

  // check if {a, b, c, d, e} vnodes are in both containers.
  for (auto iter : child_set) {
    fbl::RefPtr<fs::Vnode> vn;
    vn = LookupAndOpen(*test_dir_ptr, iter);
    ASSERT_TRUE(vn);
    VnodeF2fs *raw_vnode = reinterpret_cast<VnodeF2fs *>(vn.get());
    ASSERT_TRUE(raw_vnode->IsDirty());
    ASSERT_EQ((*raw_vnode).fbl::DoublyLinkedListable<fbl::RefPtr<VnodeF2fs>>::InContainer(), true);
    ASSERT_EQ((*raw_vnode).fbl::WAVLTreeContainable<VnodeF2fs *>::InContainer(), true);
    child_ino_set.push_back(raw_vnode->GetKey());
    vn->Close();
    vn.reset();
  }
  ASSERT_EQ(test_dir_ptr->GetSize(), kBlockSize);

  // flush dirty vnodes.
  fs().SyncFs();

  // check if dirty vnodes are removed from dirty_list_
  ASSERT_TRUE(fs().GetVCache().IsDirtyListEmpty());
  for (auto iter : child_set) {
    fbl::RefPtr<fs::Vnode> vn;
    vn = LookupAndOpen(*test_dir_ptr, iter);
    ASSERT_TRUE(vn);
    VnodeF2fs *raw_vnode = reinterpret_cast<VnodeF2fs *>(vn.get());
    ASSERT_FALSE(raw_vnode->IsDirty());
    ASSERT_FALSE((*raw_vnode).fbl::DoublyLinkedListable<fbl::RefPtr<VnodeF2fs>>::InContainer());
    ASSERT_EQ((*raw_vnode).fbl::WAVLTreeContainable<VnodeF2fs *>::InContainer(), true);
    vn->Close();
  }

  // remove "b" and "d".
  dir_.DeleteDir("b");
  deleted_child_set.push_back("b");
  dir_.DeleteDir("d");
  deleted_child_set.push_back("d");

  // free nids for b and d.
  fs().SyncFs();

  // check if nodemgr and vnode cache remove b and d.
  int i = 0;
  for (auto iter : child_set) {
    fbl::RefPtr<fs::Vnode> vn;
    auto child = find(deleted_child_set.begin(), deleted_child_set.end(), iter);
    vn = LookupAndOpen(*test_dir_ptr, iter);
    if (child != deleted_child_set.end()) {
      ASSERT_FALSE(vn);
      ino_t ino = child_ino_set.at(i);
      fbl::RefPtr<VnodeF2fs> vn2;
      ASSERT_EQ(fs().GetVCache().Lookup(ino, &vn2), ZX_ERR_NOT_FOUND);
      NodeInfo ni;
      fs().GetNodeManager().GetNodeInfo(ino, ni);
      ASSERT_FALSE(ni.blk_addr);
    } else {
      ASSERT_TRUE(vn);
      VnodeF2fs *raw_vnode = reinterpret_cast<VnodeF2fs *>(vn.get());
      ASSERT_FALSE(raw_vnode->IsDirty());
      ASSERT_FALSE((*raw_vnode).fbl::DoublyLinkedListable<fbl::RefPtr<VnodeF2fs>>::InContainer());
      ASSERT_EQ((*raw_vnode).fbl::WAVLTreeContainable<VnodeF2fs *>::InContainer(), true);
      vn->Close();
      ino_t ino = child_ino_set.at(i);
      fbl::RefPtr<VnodeF2fs> vn2;
      ASSERT_EQ(fs().GetVCache().Lookup(ino, &vn2), ZX_OK);
      NodeInfo ni;
      fs().GetNodeManager().GetNodeInfo(ino, ni);
      ASSERT_TRUE(ni.blk_addr);
    }
    ++i;
  }
}

TEST_F(VnodeCacheTest, VnodeCacheExceptionCase) {
  fbl::RefPtr<VnodeF2fs> new_vnode;
  // Check Create() exception
  ASSERT_EQ(GetDirtyVnodeCount(), 2U);
  ASSERT_EQ(GetCachedVnodeCount(), 2U);
  ASSERT_EQ(fs().GetVnode(fs().GetSuperblockInfo().GetNodeIno()).status_value(), ZX_ERR_NOT_FOUND);

  // Check Add() exception
  auto &test_vnode = dir();
  ASSERT_EQ(GetDirtyVnodeCount(), 2U);
  ASSERT_EQ(GetCachedVnodeCount(), 2U);
  ASSERT_EQ(fs().GetVCache().Add(&test_vnode), ZX_ERR_ALREADY_EXISTS);
  ASSERT_EQ(GetDirtyVnodeCount(), 2U);
  ASSERT_EQ(GetCachedVnodeCount(), 2U);

  // Check AddDirty() exception
  ASSERT_EQ(fs().GetVCache().AddDirty(test_vnode), ZX_ERR_ALREADY_EXISTS);
  ASSERT_EQ(GetDirtyVnodeCount(), 2U);
  ASSERT_EQ(GetCachedVnodeCount(), 2U);

  // Check ForAllVnodes() callback function
  ASSERT_EQ(
      fs().GetVCache().ForAllVnodes([](fbl::RefPtr<VnodeF2fs> &vnode) { return ZX_ERR_STOP; }),
      ZX_OK);

  ASSERT_EQ(fs().GetVCache().ForAllVnodes(
                [](fbl::RefPtr<VnodeF2fs> &vnode) { return ZX_ERR_INVALID_ARGS; }),
            ZX_ERR_INVALID_ARGS);

  ASSERT_EQ(
      fs().GetVCache().ForDirtyVnodesIf([](fbl::RefPtr<VnodeF2fs> &vnode) { return ZX_ERR_STOP; },
                                        [](fbl::RefPtr<VnodeF2fs> &vnode) { return ZX_OK; }),
      ZX_OK);

  ASSERT_EQ(fs().GetVCache().ForDirtyVnodesIf(
                [](fbl::RefPtr<VnodeF2fs> &vnode) { return ZX_ERR_INVALID_ARGS; },
                [](fbl::RefPtr<VnodeF2fs> &vnode) { return ZX_OK; }),
            ZX_ERR_INVALID_ARGS);

  // Check Reset()
  fs().Sync();
  ASSERT_EQ(GetDirtyVnodeCount(), 0U);
  ASSERT_EQ(GetCachedVnodeCount(), 2U);

  fs().GetVCache().Reset();
  ASSERT_EQ(GetDirtyVnodeCount(), 0U);
  ASSERT_EQ(GetCachedVnodeCount(), 0U);
}

TEST_F(VnodeCacheTest, VnodeActivation) {
  Dir *test_dir_ptr = &dir();

  std::string child_name = "file";
  dir_.CreateChild(S_IFDIR, child_name);

  fbl::RefPtr<fs::Vnode> test_vnode;
  test_vnode = LookupAndOpen(*test_dir_ptr, child_name);
  fbl::RefPtr<VnodeF2fs> test_f2fs_vnode = fbl::RefPtr<VnodeF2fs>::Downcast(std::move(test_vnode));
  ASSERT_TRUE(test_f2fs_vnode->IsActive());
  ASSERT_EQ(test_f2fs_vnode->GetNameView().compare(child_name), 0);
  ASSERT_EQ(test_f2fs_vnode->Close(), ZX_OK);

  auto raw_pointer = test_f2fs_vnode.get();
  test_f2fs_vnode.reset();
  // "file" is active as VnodeCache::dirty_list_ keeps its ref.
  ASSERT_TRUE(raw_pointer->IsActive());

  fs().SyncFs();
  // "file" is inactive after checkpoint writes its vnode to disk.
  ASSERT_FALSE(raw_pointer->IsActive());

  // Get refptr for "file" from the vnode cache while it is being recycled.
  std::thread thread1 = std::thread([&]() {
    int iter = 10000;
    while (--iter) {
      ASSERT_TRUE(fs().GetVnode(raw_pointer->Ino()).is_ok());
    }
  });
  std::thread thread2 = std::thread([&]() {
    int iter = 10000;
    while (--iter) {
      ASSERT_TRUE(fs().GetVnode(raw_pointer->Ino()).is_ok());
    }
  });

  thread1.join();
  thread2.join();

  ASSERT_FALSE(raw_pointer->IsActive());
}

TEST_F(VnodeCacheTest, PageUseAfterFree) {
  Dir *test_dir_ptr = &dir();

  std::string child_name = "uaf_dir";
  dir_.CreateChild(S_IFDIR, child_name);

  fbl::RefPtr<fs::Vnode> test_vnode;
  test_vnode = LookupAndOpen(*test_dir_ptr, child_name);
  fbl::RefPtr<VnodeF2fs> test_f2fs_vnode = fbl::RefPtr<VnodeF2fs>::Downcast(std::move(test_vnode));

  LockedPage locked_page;
  ASSERT_EQ(test_f2fs_vnode->GrabLockedPage(0, &locked_page), ZX_OK);
  fbl::RefPtr<Page> page = locked_page.release();

  // Flush dirty vnodes so that test_f2fs_vnode is clean and removed from dirty_list_.
  fs().SyncFs();

  auto raw_pointer = test_f2fs_vnode.get();
  const ino_t target_ino = raw_pointer->Ino();
  ASSERT_EQ(test_f2fs_vnode->Close(), ZX_OK);
  test_f2fs_vnode.reset();

  // Even though all direct VnodeF2fs handles have been released, holding an active Page
  // must keep the vnode active and prevent it from being evicted/destroyed.
  ASSERT_TRUE(raw_pointer->IsActive());

  {
    fs::SharedLock lock(f2fs::GetGlobalLock());
    fs().GetVCache().Shrink();
  }

  // The vnode must still be present in the cache.
  fbl::RefPtr<VnodeF2fs> lookup_vnode;
  ASSERT_EQ(fs().GetVCache().Lookup(target_ino, &lookup_vnode), ZX_OK);
  ASSERT_EQ(lookup_vnode.get(), raw_pointer);
  lookup_vnode.reset();

  // Operating on the Page must be safe and not cause UAF.
  page->SetDirty();
  ASSERT_EQ(&page->GetVnode(), raw_pointer);
  ASSERT_EQ(&page->GetFileCache(), &raw_pointer->GetFileCache());

  // Release the page reference.
  page.reset();

  // Checkpoint to flush dirty directory pages and clear dirty_list_.
  fs().SyncFs();

  // Now the vnode should be inactive since no pages or handles reference it.
  ASSERT_FALSE(raw_pointer->IsActive());

  // Shrink should now safely evict the inactive vnode.
  {
    fs::SharedLock lock(f2fs::GetGlobalLock());
    fs().GetVCache().Shrink();
  }
  ASSERT_EQ(fs().GetVCache().Lookup(target_ino, &lookup_vnode), ZX_ERR_NOT_FOUND);
}

TEST_F(VnodeCacheTest, PageDowngradeDeadlockAvoidance) {
  Dir *test_dir_ptr = &dir();

  std::string child_name = "deadlock_dir";
  dir_.CreateChild(S_IFDIR, child_name);

  fbl::RefPtr<fs::Vnode> test_vnode;
  test_vnode = LookupAndOpen(*test_dir_ptr, child_name);
  fbl::RefPtr<VnodeF2fs> test_f2fs_vnode = fbl::RefPtr<VnodeF2fs>::Downcast(std::move(test_vnode));

  LockedPage locked_page;
  ASSERT_EQ(test_f2fs_vnode->GrabLockedPage(0, &locked_page), ZX_OK);
  fbl::RefPtr<Page> page = locked_page.release();

  // Flush dirty vnodes so that test_f2fs_vnode is clean and removed from dirty_list_.
  fs().SyncFs();

  auto raw_pointer = test_f2fs_vnode.get();
  const ino_t target_ino = raw_pointer->Ino();
  ASSERT_EQ(test_f2fs_vnode->Close(), ZX_OK);
  // Release direct vnode handle. The only remaining strong reference keeping the vnode alive
  // is the active Page (page->vnode_).
  test_f2fs_vnode.reset();
  ASSERT_TRUE(raw_pointer->IsActive());

  // Under high memory pressure, dropping the last vnode reference during Page::Downgrade()
  // triggers VnodeF2fs::RecycleNode() -> CleanupCache() -> EvictCleanPages().
  // EvictCleanPages() requires exclusive tree_lock_.
  // Verify that Downgrade() drops tree_lock_ before the vnode reference is destroyed,
  // avoiding a re-entrant deadlock.
  fs().SetMemoryPressure(MemoryPressure::kHigh);
  page.reset();
  fs().SetMemoryPressure(MemoryPressure::kUnknown);

  // Now the vnode should be inactive and its clean page evicted.
  ASSERT_FALSE(raw_pointer->IsActive());

  // Shrink should safely evict the inactive vnode.
  {
    fs::SharedLock lock(f2fs::GetGlobalLock());
    fs().GetVCache().Shrink();
  }
  fbl::RefPtr<VnodeF2fs> lookup_vnode;
  ASSERT_EQ(fs().GetVCache().Lookup(target_ino, &lookup_vnode), ZX_ERR_NOT_FOUND);
}

}  // namespace
}  // namespace f2fs
