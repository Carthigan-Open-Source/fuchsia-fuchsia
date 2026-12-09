// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <cstddef>
#include <cstdio>
#include <cstring>
#include <memory>
#include <string>
#include <string_view>
#include <unordered_set>

#include <gtest/gtest.h>

#include "src/storage/f2fs/f2fs.h"
#include "src/storage/f2fs/fsck.h"
#include "src/storage/lib/block_client/cpp/fake_block_device.h"
#include "unit_lib.h"

namespace f2fs {
namespace {

class DirectoryTest : public F2fsFakeDevTestFixture {
 public:
  DirectoryTest()
      : F2fsFakeDevTestFixture(TestOptions{.mount_options = {{MountOption::kInlineDentry, 0}}}) {}
};

TEST(DentryHashTest, BytesFollowingName) {
  // The hash code of a name does not depend on the bytes following the name.
  constexpr std::string_view kName = "c.";
  constexpr char kSlot[kDentrySlotLen] = {'c', '.', '.'};
  EXPECT_NE(DentryHash(kName), 0U);
  EXPECT_EQ(DentryHash(std::string_view(kSlot, kName.length())), DentryHash(kName));
}

TEST_F(DirectoryTest, NameInReusedSlot) {
  // "c." takes the slot that "ab." had, so '.' follows the name in the slot. fsck in TearDown()
  // checks the hash code of the entry.
  FileTester::CreateChild(root_dir_.get(), S_IFREG, "ab.");
  FileTester::DeleteChild(root_dir_.get(), "ab.", false);
  FileTester::CreateChild(root_dir_.get(), S_IFREG, "c.");
}

TEST_F(DirectoryTest, DentryReuse) {
  zx::result test_dir = root_dir_->Create("test", fs::CreationType::kDirectory);
  ASSERT_TRUE(test_dir.is_ok()) << test_dir.status_string();

  fbl::RefPtr<VnodeF2fs> test_dir_vn = fbl::RefPtr<VnodeF2fs>::Downcast(*std::move(test_dir));

  Dir *test_dir_ptr = static_cast<Dir *>(test_dir_vn.get());

  std::unordered_set<std::string> child_set = {"a", "b", "c", "d", "e"};

  for (auto iter : child_set) {
    FileTester::CreateChild(test_dir_ptr, S_IFDIR, iter);
  }
  ASSERT_EQ(test_dir_vn->GetSize(), kBlockSize);

  // remove "b" and "d"
  FileTester::DeleteChild(test_dir_ptr, "b");
  child_set.erase("b");
  FileTester::DeleteChild(test_dir_ptr, "d");
  child_set.erase("d");

  // Check remain children are in first dentry page
  FileTester::CheckChildrenInBlock(test_dir_ptr, 0, child_set);

  // create "f" and "g", and rename "a" to "h"
  FileTester::CreateChild(test_dir_ptr, S_IFDIR, "f");
  child_set.insert("f");
  FileTester::CreateChild(test_dir_ptr, S_IFDIR, "g");
  child_set.insert("g");

  ASSERT_EQ(test_dir_ptr->Rename(test_dir_vn, "a", "h", true, true), ZX_OK);
  child_set.erase("a");
  child_set.insert("h");

  // Check children are in first dentry page
  FileTester::CheckChildrenInBlock(test_dir_ptr, 0, child_set);

  // fill all dentry slots in first dentry page
  auto child_count = child_set.size();
  for (; child_count < kNrDentryInBlock - 2; ++child_count) {
    FileTester::CreateChild(test_dir_ptr, S_IFDIR, std::to_string(child_count));
    child_set.insert(std::to_string(child_count));
  }

  // Dir size should not be increased yet
  ASSERT_EQ(test_dir_vn->GetSize(), kBlockSize);

  // Check children are in first dentry page
  FileTester::CheckChildrenInBlock(test_dir_ptr, 0, child_set);

  // if one more child created, new dentry page will be allocated
  std::unordered_set<std::string> child_set_second_page;
  FileTester::CreateChild(test_dir_ptr, S_IFDIR, std::to_string(child_count));
  child_set_second_page.insert(std::to_string(child_count));

  ASSERT_EQ(test_dir_vn->GetSize(), kBlockSize * 2);

  FileTester::CheckChildrenInBlock(test_dir_ptr, 1, child_set_second_page);

  // Delete the last child, then the second page should not be accessed
  FileTester::DeleteChild(test_dir_ptr, std::to_string(child_count));
  std::unordered_set<std::string> empty_set;
  FileTester::CheckChildrenInBlock(test_dir_ptr, 1, empty_set);

  // Delete all children, then check empty dir
  for (auto iter : child_set) {
    FileTester::DeleteChild(test_dir_ptr, iter);
  }
  FileTester::CheckChildrenInBlock(test_dir_ptr, 0, empty_set);

  ASSERT_EQ(test_dir_vn->Close(), ZX_OK);
  test_dir_vn = nullptr;
}

TEST_F(DirectoryTest, DentryBucket) {
  zx::result test_dir = root_dir_->Create("test", fs::CreationType::kDirectory);
  ASSERT_TRUE(test_dir.is_ok()) << test_dir.status_string();

  fbl::RefPtr<VnodeF2fs> test_dir_vn = fbl::RefPtr<VnodeF2fs>::Downcast(*std::move(test_dir));

  Dir *test_dir_ptr = static_cast<Dir *>(test_dir_vn.get());

  // fill level-0 dentry blocks, since it has only one bucket
  std::unordered_set<std::string> child_set;
  unsigned int child_count = 0;
  for (; child_count < kNrDentryInBlock * 2 - 2; ++child_count) {
    FileTester::CreateChild(test_dir_ptr, S_IFDIR, std::to_string(child_count));
    child_set.insert(std::to_string(child_count));
  }

  // size should be as same as 2 pages
  ASSERT_EQ(test_dir_vn->GetSize(), kBlockSize * 2);

  // at level 1, child will be devided into two buckets, depending on their hash value
  std::unordered_set<std::string> first_bucket_child;
  std::unordered_set<std::string> second_bucket_child;
  for (; child_count < kNrDentryInBlock * 3 - 2; ++child_count) {
    std::string name(std::to_string(child_count));
    FileTester::CreateChild(test_dir_ptr, S_IFDIR, name);

    auto bucket_id = DentryHash(name) % 2;

    if (bucket_id == 0) {
      first_bucket_child.insert(name);
    } else {
      second_bucket_child.insert(name);
    }
  }

  // check level 1, bucket 0
  auto bidx = DirBlockIndex(1, 0, 0);
  FileTester::CheckChildrenInBlock(test_dir_ptr, bidx, first_bucket_child);

  // delete all children in level 1, bucket 0
  for (auto iter : first_bucket_child) {
    FileTester::DeleteChild(test_dir_ptr, iter);
  }
  std::unordered_set<std::string> empty_set;
  FileTester::CheckChildrenInBlock(test_dir_ptr, bidx, empty_set);

  // check level 1, bucket 1
  bidx = DirBlockIndex(1, 0, 1);
  FileTester::CheckChildrenInBlock(test_dir_ptr, bidx, second_bucket_child);

  // delete all children in level 1, bucket 1
  for (auto iter : second_bucket_child) {
    FileTester::DeleteChild(test_dir_ptr, iter);
  }
  FileTester::CheckChildrenInBlock(test_dir_ptr, bidx, empty_set);

  // Delete all children in level 0, then check empty dir
  for (auto iter : child_set) {
    FileTester::DeleteChild(test_dir_ptr, iter);
  }
  FileTester::CheckChildrenInBlock(test_dir_ptr, 0, empty_set);

  ASSERT_EQ(test_dir_vn->Close(), ZX_OK);
  test_dir_vn = nullptr;
}

TEST_F(DirectoryTest, MultiSlotDentry) {
  auto seed = testing::UnitTest::GetInstance()->random_seed();
  srand(seed);
  std::cout << "Random seed for DirTest.MultiSlotDentry: " << seed << std::endl;

  zx::result test_dir = root_dir_->Create("test", fs::CreationType::kDirectory);
  ASSERT_TRUE(test_dir.is_ok()) << test_dir.status_string();

  fbl::RefPtr<VnodeF2fs> test_dir_vn = fbl::RefPtr<VnodeF2fs>::Downcast(*std::move(test_dir));

  Dir *test_dir_ptr = static_cast<Dir *>(test_dir_vn.get());

  // fill first dentry page
  unsigned int slots_filled = 2;
  unsigned int max_slots = (kMaxNameLen + kNameLen - 1) / kNameLen;
  std::unordered_set<std::string> child_set;
  while (slots_filled <= kNrDentryInBlock - max_slots) {
    unsigned int namelen = rand() % kMaxNameLen + 1;
    std::string name = FileTester::GetRandomName(namelen);

    unsigned int slots = (namelen + kNameLen - 1) / kNameLen;
    // After creating child, at least one more slot is needed for further testing.
    if (slots_filled + slots >= kNrDentryInBlock || child_set.find(name) != child_set.end()) {
      continue;
    }

    FileTester::CreateChild(test_dir_ptr, S_IFDIR, name);
    child_set.insert(name);

    slots_filled += slots;
  }

  // check only one dentry page
  ASSERT_EQ(test_dir_vn->GetSize(), kBlockSize);

  // Check children are in first dentry page
  FileTester::CheckChildrenInBlock(test_dir_ptr, 0, child_set);

  // New child with large name than slot, then new dentry page allocated
  std::unordered_set<std::string> child_second_page;
  unsigned int namelen = (kNrDentryInBlock - slots_filled) * kNameLen + 1;
  std::string name;
  do {
    name = FileTester::GetRandomName(namelen);
  } while (child_set.find(name) != child_set.end());

  FileTester::CreateChild(test_dir_ptr, S_IFDIR, name);
  child_second_page.insert(name);

  ASSERT_EQ(test_dir_vn->GetSize(), kBlockSize * 2);

  FileTester::CheckChildrenInBlock(test_dir_ptr, 1, child_second_page);

  // Create new child that can be written in renaming slots in the first page,
  // then dentry will be written in the first page.
  namelen = (kNrDentryInBlock - slots_filled) * kNameLen;
  do {
    name = FileTester::GetRandomName(namelen);
  } while (child_set.find(name) != child_set.end() &&
           child_second_page.find(name) != child_second_page.end());

  FileTester::CreateChild(test_dir_ptr, S_IFDIR, name);
  child_set.insert(name);

  FileTester::CheckChildrenInBlock(test_dir_ptr, 0, child_set);

  // Delete all, and check empty dir
  child_set.merge(child_second_page);
  for (auto iter : child_set) {
    FileTester::DeleteChild(test_dir_ptr, iter);
  }

  std::unordered_set<std::string> empty_set;
  FileTester::CheckChildrenInBlock(test_dir_ptr, 0, empty_set);

  ASSERT_EQ(test_dir_vn->Close(), ZX_OK);
  test_dir_vn = nullptr;
}

TEST_F(DirectoryTest, SetDentryLevel1DoWriteAndRead) {
  zx::result test_dir = root_dir_->Create("test", fs::CreationType::kDirectory);
  ASSERT_TRUE(test_dir.is_ok()) << test_dir.status_string();

  fbl::RefPtr<VnodeF2fs> test_dir_vn = fbl::RefPtr<VnodeF2fs>::Downcast(*std::move(test_dir));

  Dir *test_dir_ptr = static_cast<Dir *>(test_dir_vn.get());
  test_dir_ptr->SetDirLevel(1);
  ASSERT_EQ(test_dir_ptr->GetDirLevel(), 1);

  // test_dir has two buckets in level 0.
  std::unordered_set<std::string> child_set;
  unsigned int child_count = 0;

  std::unordered_set<std::string> first_bucket_child;
  std::unordered_set<std::string> second_bucket_child;
  for (; child_count < kNrDentryInBlock - 2; ++child_count) {
    std::string name(std::to_string(child_count));
    FileTester::CreateChild(test_dir_ptr, S_IFDIR, name);

    auto bucket_id = DentryHash(name) % 2;

    if (bucket_id == 0) {
      first_bucket_child.insert(name);
    } else {
      second_bucket_child.insert(name);
    }
  }

  // check level 0, bucket 0
  auto bidx = DirBlockIndex(0, 1, 0);
  FileTester::CheckChildrenInBlock(test_dir_ptr, bidx, first_bucket_child);

  // delete all children in level 0, bucket 0
  for (auto iter : first_bucket_child) {
    FileTester::DeleteChild(test_dir_ptr, iter);
  }
  std::unordered_set<std::string> empty_set;
  FileTester::CheckChildrenInBlock(test_dir_ptr, bidx, empty_set);

  // check level 0, bucket 1
  bidx = DirBlockIndex(0, 1, 1);
  FileTester::CheckChildrenInBlock(test_dir_ptr, bidx, second_bucket_child);

  // delete all children in level 0, bucket 1
  for (auto iter : second_bucket_child) {
    FileTester::DeleteChild(test_dir_ptr, iter);
  }
  FileTester::CheckChildrenInBlock(test_dir_ptr, bidx, empty_set);

  ASSERT_EQ(test_dir_vn->Close(), ZX_OK);
  test_dir_vn = nullptr;
}

constexpr std::string_view kTestDirName = "dir";

// A filesystem image where the root directory has |kTestDirName| and it has files.
struct DirImage {
  std::unique_ptr<BcacheMapper> bc;
  nid_t dir_ino = 0;
  // The file that is created last in |kTestDirName|
  nid_t child_ino = 0;
  std::string child_name;
};

class DentryTest : public testing::TestWithParam<bool> {
 public:
  DentryTest() { options_.SetValue(MountOption::kInlineDentry, IsInlineDir()); }

 protected:
  bool IsInlineDir() const { return GetParam(); }

  // It creates |kTestDirName| on a new filesystem. When |fill_slots| is set, it creates files
  // in the directory until the last file takes the last slot of the inline directory or the
  // first dentry block. Otherwise, it creates a file. Every file name fits in a slot.
  void CreateImage(bool fill_slots, DirImage *out) {
    FileTester::MkfsOnFakeDev(&out->bc);
    std::unique_ptr<F2fs> fs;
    async::Loop loop(&kAsyncLoopConfigAttachToCurrentThread);
    FileTester::MountWithOptions(loop.dispatcher(), options_, &out->bc, &fs);

    fbl::RefPtr<VnodeF2fs> root;
    FileTester::CreateRoot(fs.get(), &root);
    fbl::RefPtr<Dir> root_dir = fbl::RefPtr<Dir>::Downcast(std::move(root));
    zx::result dir = root_dir->Create(kTestDirName, fs::CreationType::kDirectory);
    ASSERT_TRUE(dir.is_ok()) << dir.status_string();
    fbl::RefPtr<Dir> dir_vnode = fbl::RefPtr<Dir>::Downcast(*std::move(dir));
    out->dir_ino = dir_vnode->GetKey();

    // The first two slots are for "." and "..".
    const size_t max_slots = IsInlineDir() ? dir_vnode->MaxInlineDentry() : kNrDentryInBlock;
    const size_t nchildren = fill_slots ? max_slots - 2 : 1;
    for (size_t i = 0; i < nchildren; ++i) {
      char name[kDentrySlotLen + 1];
      std::snprintf(name, sizeof(name), "child%03zu", i);
      zx::result child = dir_vnode->Create(name, fs::CreationType::kFile);
      ASSERT_TRUE(child.is_ok()) << child.status_string();
      out->child_ino = fbl::RefPtr<VnodeF2fs>::Downcast(*child)->GetKey();
      out->child_name = name;
      ASSERT_EQ(child->Close(), ZX_OK);
    }
    ASSERT_EQ(dir_vnode->TestFlag(InodeInfoFlag::kInlineDentry), IsInlineDir());

    ASSERT_EQ(dir_vnode->Close(), ZX_OK);
    dir_vnode = nullptr;
    ASSERT_EQ(root_dir->Close(), ZX_OK);
    root_dir = nullptr;
    FileTester::Unmount(std::move(fs), &out->bc);
  }

  // It sets the name length of the directory entry for |image.child_name| to |name_len| on
  // disk. It also sets the hash code of the entry to that of the name in the new length as
  // far as the name stays in the block, so the name length is the only field that can be
  // invalid. Then, it runs fsck.
  void SetNameLengthAndRunFsck(DirImage &image, uint16_t name_len, zx_status_t *fsck_status) {
    FsckWorker fsck(std::move(image.bc), FsckOptions{.repair = false});
    ASSERT_EQ(fsck.DoMount(), ZX_OK);

    BlockBuffer<Node> node_block;
    zx::result node_info = fsck.ReadNodeBlock(image.dir_ino, node_block);
    ASSERT_TRUE(node_info.is_ok());
    if (IsInlineDir()) {
      // Inline entries stay in the inode block.
      ASSERT_NO_FATAL_FAILURE(SetNameLength(node_block.get<uint8_t>(), image, name_len));
      ASSERT_EQ(fsck.WriteBlock(&node_block, node_info->blk_addr), ZX_OK);
    } else {
      const Inode &inode = node_block->i;
      const size_t extra_isize =
          (inode.i_inline & kExtraAttr) ? LeToCpu(inode.i_extra_isize) / sizeof(uint32_t) : 0;
      const block_t dentry_block_addr = LeToCpu(inode.i_addr[extra_isize]);
      BlockBuffer<DentryBlock> dentry_block;
      ASSERT_EQ(fsck.ReadBlock(&dentry_block, dentry_block_addr), ZX_OK);
      ASSERT_NO_FATAL_FAILURE(SetNameLength(dentry_block.get<uint8_t>(), image, name_len));
      ASSERT_EQ(fsck.WriteBlock(&dentry_block, dentry_block_addr), ZX_OK);
    }

    *fsck_status = fsck.Run();
    image.bc = fsck.Destroy();
  }

  // It gets the results of Dir::Lookup() for |image.child_name| and Dir::Readdir() on
  // |kTestDirName|.
  void LookupAndReaddir(DirImage &image, zx_status_t *lookup_status, zx_status_t *readdir_status) {
    std::unique_ptr<F2fs> fs;
    async::Loop loop(&kAsyncLoopConfigAttachToCurrentThread);
    FileTester::MountWithOptions(loop.dispatcher(), options_, &image.bc, &fs);

    fbl::RefPtr<VnodeF2fs> root;
    FileTester::CreateRoot(fs.get(), &root);
    fbl::RefPtr<Dir> root_dir = fbl::RefPtr<Dir>::Downcast(std::move(root));
    fbl::RefPtr<fs::Vnode> vnode;
    ASSERT_EQ(root_dir->Lookup(kTestDirName, &vnode), ZX_OK);
    fbl::RefPtr<Dir> dir_vnode = fbl::RefPtr<Dir>::Downcast(std::move(vnode));

    fbl::RefPtr<fs::Vnode> child;
    *lookup_status = dir_vnode->Lookup(image.child_name, &child);
    if (child) {
      EXPECT_EQ(child->Close(), ZX_OK);
      child = nullptr;
    }
    fs::VdirCookie cookie;
    // It is large enough to have every entry of a dentry block.
    auto dirents = std::make_unique<uint8_t[]>(kBlockSize * 2);
    size_t len = 0;
    *readdir_status = dir_vnode->Readdir(&cookie, dirents.get(), kBlockSize * 2, &len);

    ASSERT_EQ(dir_vnode->Close(), ZX_OK);
    dir_vnode = nullptr;
    ASSERT_EQ(root_dir->Close(), ZX_OK);
    root_dir = nullptr;
    FileTester::Unmount(std::move(fs), &image.bc);
  }

  // It sets the name length of the directory entry for |image.child_name| to |name_len| in the
  // page that keeps the entry after Dir::Lookup() puts the entry in DirEntryCache. Then, it
  // unlinks the child, and gets whether DirEntryCache still has |image.child_name|.
  void UnlinkWithNameLength(DirImage &image, uint16_t name_len, zx_status_t *unlink_status,
                            bool *in_cache) {
    std::unique_ptr<F2fs> fs;
    async::Loop loop(&kAsyncLoopConfigAttachToCurrentThread);
    FileTester::MountWithOptions(loop.dispatcher(), options_, &image.bc, &fs);

    fbl::RefPtr<VnodeF2fs> root;
    FileTester::CreateRoot(fs.get(), &root);
    fbl::RefPtr<Dir> root_dir = fbl::RefPtr<Dir>::Downcast(std::move(root));
    fbl::RefPtr<fs::Vnode> vnode;
    ASSERT_EQ(root_dir->Lookup(kTestDirName, &vnode), ZX_OK);
    fbl::RefPtr<Dir> dir_vnode = fbl::RefPtr<Dir>::Downcast(std::move(vnode));

    fbl::RefPtr<fs::Vnode> child;
    ASSERT_EQ(dir_vnode->Lookup(image.child_name, &child), ZX_OK);
    child = nullptr;
    ASSERT_TRUE(dir_vnode->GetDirEntryCache().IsElementInCache(image.child_name));
    {
      LockedPage page;
      if (IsInlineDir()) {
        // Inline entries stay in the inode block.
        ASSERT_EQ(fs->GetNodeManager().GetNodePage(dir_vnode->Ino(), &page), ZX_OK);
      } else {
        zx::result dentry_page = dir_vnode->FindDataPage(0);
        ASSERT_TRUE(dentry_page.is_ok()) << dentry_page.status_string();
        page = std::move(*dentry_page);
      }
      ASSERT_NO_FATAL_FAILURE(SetNameLength(page->GetAddress<uint8_t>(), image, name_len));
    }
    *unlink_status = dir_vnode->Unlink(image.child_name, false);
    *in_cache = dir_vnode->GetDirEntryCache().IsElementInCache(image.child_name);

    ASSERT_EQ(dir_vnode->Close(), ZX_OK);
    dir_vnode = nullptr;
    ASSERT_EQ(root_dir->Close(), ZX_OK);
    root_dir = nullptr;
    FileTester::Unmount(std::move(fs), &image.bc);
  }

 private:
  // It finds the directory entry and the name of |image.child_name| in |block|, and updates
  // the name length and the hash code of the entry.
  void SetNameLength(uint8_t *block, const DirImage &image, uint16_t name_len) {
    const std::string_view block_view(reinterpret_cast<const char *>(block), kBlockSize);
    const DirEntry child = {
        .hash_code = CpuToLe(DentryHash(image.child_name)),
        .ino = CpuToLe(image.child_ino),
        .name_len = CpuToLe(static_cast<uint16_t>(image.child_name.length())),
    };
    const size_t entry_offset = block_view.find(
        std::string_view(reinterpret_cast<const char *>(&child), offsetof(DirEntry, file_type)));
    ASSERT_NE(entry_offset, std::string_view::npos);
    const size_t name_offset = block_view.find(image.child_name);
    ASSERT_NE(name_offset, std::string_view::npos);

    DirEntry entry;
    std::memcpy(&entry, &block[entry_offset], sizeof(entry));
    entry.name_len = CpuToLe(name_len);
    // The name of the last slot in a dentry block ends at the end of |block|.
    entry.hash_code = CpuToLe(DentryHash(block_view.substr(name_offset, name_len)));
    std::memcpy(&block[entry_offset], &entry, sizeof(entry));
  }

  MountOptions options_;
};

TEST_P(DentryTest, ZeroNameLength) {
  DirImage image;
  ASSERT_NO_FATAL_FAILURE(CreateImage(/*fill_slots=*/false, &image));

  zx_status_t fsck_status = ZX_OK;
  ASSERT_NO_FATAL_FAILURE(SetNameLengthAndRunFsck(image, 0, &fsck_status));
  EXPECT_EQ(fsck_status, ZX_ERR_INTERNAL);

  zx_status_t lookup_status = ZX_OK, readdir_status = ZX_OK;
  ASSERT_NO_FATAL_FAILURE(LookupAndReaddir(image, &lookup_status, &readdir_status));
  EXPECT_EQ(lookup_status, ZX_ERR_NOT_FOUND);
  EXPECT_EQ(readdir_status, ZX_ERR_IO_DATA_INTEGRITY);
}

TEST_P(DentryTest, NameLengthOverMaxNameLen) {
  DirImage image;
  ASSERT_NO_FATAL_FAILURE(CreateImage(/*fill_slots=*/false, &image));

  zx_status_t fsck_status = ZX_OK;
  ASSERT_NO_FATAL_FAILURE(SetNameLengthAndRunFsck(image, kMaxNameLen + 1, &fsck_status));
  EXPECT_EQ(fsck_status, ZX_ERR_INTERNAL);

  zx_status_t lookup_status = ZX_OK, readdir_status = ZX_OK;
  ASSERT_NO_FATAL_FAILURE(LookupAndReaddir(image, &lookup_status, &readdir_status));
  EXPECT_EQ(lookup_status, ZX_ERR_NOT_FOUND);
  EXPECT_EQ(readdir_status, ZX_ERR_IO_DATA_INTEGRITY);
}

TEST_P(DentryTest, NameBeyondLastSlot) {
  DirImage image;
  ASSERT_NO_FATAL_FAILURE(CreateImage(/*fill_slots=*/true, &image));

  // The name of the last file needs two slots while it has only the last slot.
  zx_status_t fsck_status = ZX_OK;
  ASSERT_NO_FATAL_FAILURE(SetNameLengthAndRunFsck(image, kDentrySlotLen + 1, &fsck_status));
  EXPECT_EQ(fsck_status, ZX_ERR_INTERNAL);

  zx_status_t lookup_status = ZX_OK, readdir_status = ZX_OK;
  ASSERT_NO_FATAL_FAILURE(LookupAndReaddir(image, &lookup_status, &readdir_status));
  EXPECT_EQ(lookup_status, ZX_ERR_NOT_FOUND);
  EXPECT_EQ(readdir_status, ZX_ERR_IO_DATA_INTEGRITY);
}

// Dir::Unlink() gets the entry from DirEntryCache, and it finds the invalid name length when it
// removes the entry.
TEST_P(DentryTest, UnlinkEntryWithZeroNameLength) {
  DirImage image;
  ASSERT_NO_FATAL_FAILURE(CreateImage(/*fill_slots=*/false, &image));

  zx_status_t unlink_status = ZX_ERR_INTERNAL;
  bool in_cache = true;
  ASSERT_NO_FATAL_FAILURE(UnlinkWithNameLength(image, 0, &unlink_status, &in_cache));
  EXPECT_EQ(unlink_status, ZX_OK);
  EXPECT_FALSE(in_cache);
}

INSTANTIATE_TEST_SUITE_P(DentryTest, DentryTest, testing::Bool(),
                         [](const testing::TestParamInfo<bool> &info) {
                           return info.param ? "InlineDir" : "DentryBlock";
                         });

}  // namespace
}  // namespace f2fs
