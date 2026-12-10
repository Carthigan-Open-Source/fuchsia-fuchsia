// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <numeric>

#include <gtest/gtest.h>
#include <safemath/checked_math.h>

#include "src/storage/f2fs/f2fs.h"
#include "src/storage/f2fs/test/unit/test_env.h"
#include "src/storage/lib/block_client/cpp/fake_block_device.h"
#include "unit_lib.h"

namespace f2fs {
namespace {

class VnodeTest : public F2fsTest {
 protected:
  VnodeTest() : F2fsTest(TestEnvOptions{}.SetMountOption(MountOption::kInlineDentry, 0)) {}
};

template <typename T>
void VgetFaultInjetionAndTest(F2fsTestEnv &env, std::string_view name, T fault_injection,
                              zx_status_t expected_status) {
  F2fs &fs = env.fs();
  // Create a child
  FileTester::CreateChild(&env.root(), S_IFDIR, name);
  // Log updates on disk
  fs.SyncFs();

  // Check if the child is okay
  OpenVnode<Dir> test_vnode = env.OpenDir(env.root(), name);
  ASSERT_TRUE(test_vnode);
  nid_t nid = test_vnode->GetKey();
  ASSERT_FALSE(test_vnode->IsDirty());
  ASSERT_EQ(name, test_vnode->GetNameView());

  // fault injection on the inode page after evicting the child from vnode cache
  ASSERT_EQ(fs.GetVCache().Evict(test_vnode.get()), ZX_OK);
  test_vnode.Close();
  {
    LockedPage node_page;
    ASSERT_EQ(fs.GetNodeManager().GetNodePage(nid, &node_page), ZX_OK);
    Node *node = node_page->GetAddress<Node>();
    fault_injection(node);
    node_page.SetDirty();
  }

  // Create the child from the faulty node page
  auto vnode_or = fs.GetVnode(nid);
  ASSERT_EQ(vnode_or.status_value(), expected_status);
  if (expected_status == ZX_OK) {
    vnode_or->Close();
  }
}

TEST_F(VnodeTest, Time) TA_NO_THREAD_SAFETY_ANALYSIS {
  std::string dir_name("test");
  OpenVnode<Dir> test_vnode = env_.CreateDir(root(), dir_name);
  ASSERT_TRUE(test_vnode);

  ASSERT_EQ(test_vnode->GetNameView(), dir_name);

  timespec cur_time;
  clock_gettime(CLOCK_REALTIME, &cur_time);
  ASSERT_LE(zx::duration(test_vnode->GetTime<Timestamps::AccessTime>()), zx::duration(cur_time));
  ASSERT_LE(zx::duration(test_vnode->GetTime<Timestamps::ChangeTime>()), zx::duration(cur_time));
  ASSERT_LE(zx::duration(test_vnode->GetTime<Timestamps::ModificationTime>()),
            zx::duration(cur_time));
}

TEST_F(VnodeTest, Advise) TA_NO_THREAD_SAFETY_ANALYSIS {
  std::string dir_name("test");
  OpenVnode<Dir> test_vnode = env_.CreateDir(root(), dir_name);
  ASSERT_TRUE(test_vnode);

  ASSERT_EQ(test_vnode->GetNameView(), dir_name);

  FileTester::CreateChild(test_vnode.get(), S_IFDIR, "f2fs_lower_case.avi");
  OpenVnode<Dir> file_vnode = env_.OpenDir(*test_vnode, "f2fs_lower_case.avi");
  ASSERT_TRUE(file_vnode);

  ASSERT_FALSE(file_vnode->IsAdviseSet(FAdvise::kCold));
  file_vnode.Close();

  FileTester::CreateChild(test_vnode.get(), S_IFDIR, "f2fs_upper_case.AVI");
  file_vnode = env_.OpenDir(*test_vnode, "f2fs_upper_case.AVI");
  ASSERT_TRUE(file_vnode);

  ASSERT_FALSE(file_vnode->IsAdviseSet(FAdvise::kCold));

  file_vnode->SetColdFile();
  ASSERT_TRUE(file_vnode->IsAdviseSet(FAdvise::kCold));

  file_vnode->ClearAdvise(FAdvise::kCold);
  ASSERT_FALSE(file_vnode->IsAdviseSet(FAdvise::kCold));
}

TEST_F(VnodeTest, EmptyOverridenMethods) {
  char buf[kBlockSize];
  size_t out, end;
  zx::vmo vmo;
  ASSERT_EQ(root().Read(buf, 0, kBlockSize, &out), ZX_ERR_NOT_SUPPORTED);
  ASSERT_EQ(root().Write(buf, 0, kBlockSize, &out), ZX_ERR_NOT_SUPPORTED);
  ASSERT_EQ(root().Append(buf, kBlockSize, &end, &out), ZX_ERR_NOT_SUPPORTED);
  ASSERT_EQ(root().Truncate(0), ZX_ERR_NOT_SUPPORTED);
}

TEST_F(VnodeTest, Mode) {
  OpenVnode<Dir> dir_vnode = env_.CreateDir(root(), "test_dir");
  ASSERT_TRUE(dir_vnode);

  ASSERT_TRUE(S_ISDIR(dir_vnode->GetMode()));
  ASSERT_EQ(dir_vnode->IsDir(), true);
  ASSERT_EQ(dir_vnode->IsReg(), false);
  ASSERT_EQ(dir_vnode->IsLink(), false);
  ASSERT_EQ(dir_vnode->IsChr(), false);
  ASSERT_EQ(dir_vnode->IsBlk(), false);
  ASSERT_EQ(dir_vnode->IsSock(), false);
  ASSERT_EQ(dir_vnode->IsFifo(), false);

  dir_vnode.Close();

  OpenVnode<File> file_vnode = env_.CreateFile(root(), "test_file");
  ASSERT_TRUE(file_vnode);

  ASSERT_TRUE(S_ISREG(file_vnode->GetMode()));
  ASSERT_EQ(file_vnode->IsDir(), false);
  ASSERT_EQ(file_vnode->IsReg(), true);
  ASSERT_EQ(file_vnode->IsLink(), false);
  ASSERT_EQ(file_vnode->IsChr(), false);
  ASSERT_EQ(file_vnode->IsBlk(), false);
  ASSERT_EQ(file_vnode->IsSock(), false);
  ASSERT_EQ(file_vnode->IsFifo(), false);
}

TEST_F(VnodeTest, WriteInode) {
  // 1. Check node ino exception
  ASSERT_EQ(fs().GetVnode(fs().GetSuperblockInfo().GetNodeIno()).status_value(), ZX_ERR_NOT_FOUND);

  // 2. Check GetNodePage() exception
  FileTester::CreateChild(&root(), S_IFDIR, "write_inode_dir");
  OpenVnode<Dir> test_vnode = env_.OpenDir(root(), "write_inode_dir");
  ASSERT_TRUE(test_vnode);

  // 3. Write inode
  ASSERT_TRUE(test_vnode->IsDirty());
  fs().SyncFs();
  ASSERT_FALSE(test_vnode->IsDirty());
}

TEST_F(VnodeTest, GetVnodeExceptionCase) {
  env_.DisableFsck();

  NodeManager &node_manager = fs().GetNodeManager();
  nid_t nid;

  // 1. Check GetVnode() GetNodePage() exception
  auto nid_or = node_manager.AllocNid();
  ASSERT_TRUE(nid_or.is_ok());
  nid = *nid_or;
  ASSERT_EQ(fs().GetVnode(nid).status_value(), ZX_ERR_NOT_FOUND);

  // 2. Check GetVnode() GetNlink() exception
  auto nlink_fault_inject = [](Node *node) { node->i.i_links = 0; };
  VgetFaultInjetionAndTest(env_, "nlink_dir", nlink_fault_inject, ZX_ERR_NOT_FOUND);
}

TEST_F(VnodeTest, InconsistentInlineLayout) {
  env_.DisableFsck();

  // |i_extra_isize| shifts the start of the inode's block address array and shrinks the count
  // GetAddrsPerInode() reports, so a size beyond the extra attribute fields would move that
  // start into entries the array needs, or past it entirely.
  auto beyond_extra_attrs = [](Node *node) {
    node->i.i_inline |= kExtraAttr;
    node->i.i_extra_isize = CpuToLe(uint16_t{kMaxExtraAttrSize + sizeof(uint32_t)});
  };
  VgetFaultInjetionAndTest(env_, "extra_isize_too_large", beyond_extra_attrs,
                           ZX_ERR_IO_DATA_INTEGRITY);

  // The fields start with |i_extra_isize| itself, so a size that cannot hold it describes
  // nothing.
  auto below_first_field = [](Node *node) {
    node->i.i_inline |= kExtraAttr;
    node->i.i_extra_isize = 0;
  };
  VgetFaultInjetionAndTest(env_, "extra_isize_too_small", below_first_field,
                           ZX_ERR_IO_DATA_INTEGRITY);

  // The array is indexed in units of uint32_t, so a size that is not a multiple of that does
  // not describe a boundary the array can start at.
  auto misaligned = [](Node *node) {
    node->i.i_inline |= kExtraAttr;
    node->i.i_extra_isize = CpuToLe(uint16_t{kMinExtraAttrSize + 1});
  };
  VgetFaultInjetionAndTest(env_, "extra_isize_misaligned", misaligned, ZX_ERR_IO_DATA_INTEGRITY);

  // This implementation always reserves kInlineXattrAddrs entries for an inline xattr, so an
  // image that records a different size describes a layout it cannot honor.
  auto foreign_inline_xattr_size = [](Node *node) {
    node->i.i_inline |= kExtraAttr | kInlineXattr;
    node->i.i_extra_isize = CpuToLe(uint16_t{kMaxExtraAttrSize});
    node->i.i_inline_xattr_size = CpuToLe(uint16_t{kInlineXattrAddrs + 1});
  };
  VgetFaultInjetionAndTest(env_, "inline_xattr_size_foreign", foreign_inline_xattr_size,
                           ZX_ERR_IO_DATA_INTEGRITY);

  // A layout that stays within the extra attribute fields remains loadable.
  auto valid = [](Node *node) {
    node->i.i_inline |= kExtraAttr;
    node->i.i_extra_isize = CpuToLe(uint16_t{kMaxExtraAttrSize});
  };
  VgetFaultInjetionAndTest(env_, "extra_isize_valid", valid, ZX_OK);
}

TEST_F(VnodeTest, SetAttributes) {
  OpenVnode<Dir> dir_vnode = env_.CreateDir(root(), "test_dir");
  ASSERT_TRUE(dir_vnode);

  ASSERT_EQ(dir_vnode->UpdateAttributes({}), zx::ok());
  ASSERT_EQ(dir_vnode->UpdateAttributes(
                fs::VnodeAttributesUpdate{.creation_time = 1, .modification_time = 1}),
            zx::ok());
}

TEST_F(VnodeTest, TruncateExceptionCase) TA_NO_THREAD_SAFETY_ANALYSIS {
  OpenVnode<File> file_vnode = env_.CreateFile(root(), "test_file");
  ASSERT_TRUE(file_vnode);

  // 1. Check TruncateBlocks() exception
  file_vnode->SetSize(1);
  ASSERT_EQ(file_vnode->TruncateBlocks(1), ZX_OK);
  ASSERT_EQ(file_vnode->GetSize(), 1UL);

  const pgoff_t direct_index = 1;
  const pgoff_t direct_blks = kAddrsPerBlock;
  const pgoff_t indirect_blks = static_cast<const pgoff_t>(kAddrsPerBlock) * kNidsPerBlock;
  const pgoff_t indirect_index_lv1 = direct_index + kAddrsPerInode;
  const pgoff_t indirect_index_lv2 = indirect_index_lv1 + direct_blks * 2;
  const pgoff_t indirect_index_lv3 = indirect_index_lv2 + indirect_blks * 2;
  pgoff_t indirect_index_invalid_lv4 = indirect_index_lv3 + indirect_blks * kNidsPerBlock;
  uint32_t blocksize = fs().GetSuperblockInfo().GetBlocksize();
  uint64_t invalid_size = indirect_index_invalid_lv4 * blocksize;

  file_vnode->SetSize(invalid_size);
  ASSERT_EQ(file_vnode->TruncateBlocks(invalid_size), ZX_ERR_NOT_FOUND);
  ASSERT_EQ(file_vnode->GetSize(), invalid_size);

  // 2. Check TruncateHole() exception
  file_vnode->SetSize(invalid_size);
  ASSERT_EQ(file_vnode->TruncateHole(invalid_size, invalid_size + 1), ZX_OK);
  ASSERT_EQ(file_vnode->GetSize(), invalid_size);
}

TEST_F(VnodeTest, SyncFile) {
  OpenVnode<File> file_vnode = env_.CreateFile(root(), "test_file");
  ASSERT_TRUE(file_vnode);

  // For other fsync tests, see FsyncRecoveryTest.
  // 1. Check vnode is clean
  uint64_t pre_checkpoint_ver = fs().GetSuperblockInfo().GetCheckpoint().checkpoint_ver;
  file_vnode->ClearDirty();
  ASSERT_EQ(file_vnode->SyncFile(false), ZX_OK);
  uint64_t curr_checkpoint_ver = fs().GetSuperblockInfo().GetCheckpoint().checkpoint_ver;
  ASSERT_EQ(pre_checkpoint_ver, curr_checkpoint_ver);

  // 2. Check kNeedCp
  pre_checkpoint_ver = fs().GetSuperblockInfo().GetCheckpoint().checkpoint_ver;
  file_vnode->SetFlag(InodeInfoFlag::kNeedCp);
  file_vnode->SetDirty();
  ASSERT_EQ(file_vnode->SyncFile(false), ZX_OK);
  ASSERT_FALSE(file_vnode->TestFlag(InodeInfoFlag::kNeedCp));
  curr_checkpoint_ver = fs().GetSuperblockInfo().GetCheckpoint().checkpoint_ver;
  ASSERT_EQ(pre_checkpoint_ver + 1, curr_checkpoint_ver);

  // 3. Check SpaceForRollForward()
  pre_checkpoint_ver = fs().GetSuperblockInfo().GetCheckpoint().checkpoint_ver;
  block_t temp_user_block_count = fs().GetSuperblockInfo().GetTotalBlockCount();
  fs().GetSuperblockInfo().SetTotalBlockCount(0);
  file_vnode->SetDirty();
  ASSERT_EQ(file_vnode->SyncFile(false), ZX_OK);
  ASSERT_FALSE(file_vnode->TestFlag(InodeInfoFlag::kNeedCp));
  curr_checkpoint_ver = fs().GetSuperblockInfo().GetCheckpoint().checkpoint_ver;
  ASSERT_EQ(pre_checkpoint_ver + 1, curr_checkpoint_ver);
  fs().GetSuperblockInfo().SetTotalBlockCount(temp_user_block_count);
}

TEST_F(VnodeTest, GetLockedDataPages) TA_NO_THREAD_SAFETY_ANALYSIS {
  OpenVnode<Dir> dir = env_.CreateDir(root(), "test_dir");
  ASSERT_TRUE(dir);

  constexpr pgoff_t kStartOffset = 1;
  constexpr pgoff_t kPageCount = 1000;
  constexpr pgoff_t kEndOffset = kStartOffset + kPageCount;
  constexpr pgoff_t kMidOffset = kEndOffset / 2;
  uint32_t page_count = kPageCount;
  constexpr uint32_t kPunchHoles = 10;

  // Get null block address
  {
    zx::result pages_or = dir->GetLockedDataPages(kStartOffset, kPageCount);
    ASSERT_TRUE(pages_or.is_ok());
    ASSERT_EQ(pages_or->size(), kPageCount);
    for (auto &page : *pages_or) {
      ASSERT_FALSE(page);
    }
  }

  // Make dirty pages
  {
    for (size_t i = kStartOffset; i < kEndOffset; ++i) {
      zx::result page = dir->GetNewLockedPage(i);
      ASSERT_TRUE(page.is_ok());
      page->SetDirty();
    }
  }

  // Cache hit case
  {
    zx::result pages_or = dir->GetLockedDataPages(kStartOffset, kPageCount);
    ASSERT_TRUE(pages_or.is_ok());
    ASSERT_EQ(pages_or->size(), page_count);
  }

  // Writeback dirty pages
  fs().SyncFs();

  // Punch holes at middle
  dir->TruncateHole(kMidOffset, kMidOffset + kPunchHoles);

  // Test cache miss/hit cases
  for (size_t test = 0; test < 2; ++test) {
    zx::result pages_or = dir->GetLockedDataPages(kStartOffset, kPageCount);
    ASSERT_TRUE(pages_or.is_ok());
    ASSERT_EQ(pages_or->size(), page_count);
    auto page = pages_or->begin();
    for (size_t i = kStartOffset; i < kEndOffset; ++i, ++page) {
      if (i >= kMidOffset && i < kMidOffset + kPunchHoles) {
        ASSERT_FALSE(*page);
      } else {
        ASSERT_TRUE(*page);
        ASSERT_EQ((*page)->GetKey(), i);
      }
    }
    pages_or->clear();
    dir->GetFileCache().InvalidatePages(kMidOffset);
  }
}

TEST_F(VnodeTest, PagedVmoSharedWritableSlice) TA_NO_THREAD_SAFETY_ANALYSIS {
  FileTester::CreateChild(&root(), S_IFREG, "stream_size_test");
  OpenVnode<File> file_vnode = env_.OpenFile(root(), "stream_size_test");
  ASSERT_TRUE(file_vnode);

  // Truncate file to 20480 bytes.
  ASSERT_EQ(file_vnode->Truncate(20480), ZX_OK);
  ASSERT_EQ(file_vnode->GetSize(), 20480u);

  // Shared writable backing VMOs use child slices.
  zx::vmo client_vmo;
  ASSERT_EQ(
      file_vnode->GetVmo(fuchsia_io::wire::VmoFlags::kRead | fuchsia_io::wire::VmoFlags::kWrite,
                         &client_vmo),
      ZX_OK);
  uint64_t vmo_size = 0;
  ASSERT_EQ(client_vmo.get_size(&vmo_size), ZX_OK);
  EXPECT_EQ(vmo_size, fbl::round_up(20480u, zx_system_get_page_size()));

  // Modifying the child slice's stream size does not affect server file size.
  ASSERT_EQ(client_vmo.set_stream_size(0), ZX_OK);
  EXPECT_EQ(file_vnode->GetSize(), 20480u);

  // Shared buffer with write is also permitted via child slices.
  zx::vmo shared_vmo;
  ASSERT_EQ(file_vnode->GetVmo(
                fuchsia_io::wire::VmoFlags::kSharedBuffer | fuchsia_io::wire::VmoFlags::kWrite,
                &shared_vmo),
            ZX_OK);
  ASSERT_EQ(shared_vmo.get_size(&vmo_size), ZX_OK);
  EXPECT_EQ(vmo_size, fbl::round_up(20480u, zx_system_get_page_size()));

  // Private clone with write is allowed and cannot affect server i_size.
  zx::vmo private_vmo;
  ASSERT_EQ(
      file_vnode->GetVmo(fuchsia_io::wire::VmoFlags::kPrivateClone |
                             fuchsia_io::wire::VmoFlags::kRead | fuchsia_io::wire::VmoFlags::kWrite,
                         &private_vmo),
      ZX_OK);
  ASSERT_EQ(private_vmo.set_stream_size(0), ZX_OK);
  EXPECT_EQ(file_vnode->GetSize(), 20480u);

  // Shared read-only VMO is allowed.
  zx::vmo ro_vmo;
  ASSERT_EQ(
      file_vnode->GetVmo(
          fuchsia_io::wire::VmoFlags::kSharedBuffer | fuchsia_io::wire::VmoFlags::kRead, &ro_vmo),
      ZX_OK);
}

}  // namespace
}  // namespace f2fs
