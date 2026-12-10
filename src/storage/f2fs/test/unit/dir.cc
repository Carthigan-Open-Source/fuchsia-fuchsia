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
#include "src/storage/f2fs/test/unit/test_env.h"
#include "src/storage/lib/block_client/cpp/fake_block_device.h"
#include "unit_lib.h"

namespace f2fs {
namespace {

class DirectoryTest : public F2fsTest {
 protected:
  DirectoryTest() : F2fsTest(TestEnvOptions{}.SetMountOption(MountOption::kInlineDentry, 0)) {}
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
  FileTester::CreateChild(&root(), S_IFREG, "ab.");
  FileTester::DeleteChild(&root(), "ab.", false);
  FileTester::CreateChild(&root(), S_IFREG, "c.");
}

TEST_F(DirectoryTest, DentryReuse) {
  OpenVnode<Dir> test_dir = env_.CreateDir(root(), "test");
  ASSERT_TRUE(test_dir);

  std::unordered_set<std::string> child_set = {"a", "b", "c", "d", "e"};

  for (auto iter : child_set) {
    FileTester::CreateChild(test_dir.get(), S_IFDIR, iter);
  }
  ASSERT_EQ(test_dir->GetSize(), kBlockSize);

  // remove "b" and "d"
  FileTester::DeleteChild(test_dir.get(), "b");
  child_set.erase("b");
  FileTester::DeleteChild(test_dir.get(), "d");
  child_set.erase("d");

  // Check remain children are in first dentry page
  FileTester::CheckChildrenInBlock(test_dir.get(), 0, child_set);

  // create "f" and "g", and rename "a" to "h"
  FileTester::CreateChild(test_dir.get(), S_IFDIR, "f");
  child_set.insert("f");
  FileTester::CreateChild(test_dir.get(), S_IFDIR, "g");
  child_set.insert("g");

  ASSERT_EQ(test_dir->Rename(fbl::RefPtr<Dir>(test_dir.get()), "a", "h", true, true), ZX_OK);
  child_set.erase("a");
  child_set.insert("h");

  // Check children are in first dentry page
  FileTester::CheckChildrenInBlock(test_dir.get(), 0, child_set);

  // fill all dentry slots in first dentry page
  auto child_count = child_set.size();
  for (; child_count < kNrDentryInBlock - 2; ++child_count) {
    FileTester::CreateChild(test_dir.get(), S_IFDIR, std::to_string(child_count));
    child_set.insert(std::to_string(child_count));
  }

  // Dir size should not be increased yet
  ASSERT_EQ(test_dir->GetSize(), kBlockSize);

  // Check children are in first dentry page
  FileTester::CheckChildrenInBlock(test_dir.get(), 0, child_set);

  // if one more child created, new dentry page will be allocated
  std::unordered_set<std::string> child_set_second_page;
  FileTester::CreateChild(test_dir.get(), S_IFDIR, std::to_string(child_count));
  child_set_second_page.insert(std::to_string(child_count));

  ASSERT_EQ(test_dir->GetSize(), kBlockSize * 2);

  FileTester::CheckChildrenInBlock(test_dir.get(), 1, child_set_second_page);

  // Delete the last child, then the second page should not be accessed
  FileTester::DeleteChild(test_dir.get(), std::to_string(child_count));
  std::unordered_set<std::string> empty_set;
  FileTester::CheckChildrenInBlock(test_dir.get(), 1, empty_set);

  // Delete all children, then check empty dir
  for (auto iter : child_set) {
    FileTester::DeleteChild(test_dir.get(), iter);
  }
  FileTester::CheckChildrenInBlock(test_dir.get(), 0, empty_set);
}

TEST_F(DirectoryTest, DentryBucket) {
  OpenVnode<Dir> test_dir = env_.CreateDir(root(), "test");
  ASSERT_TRUE(test_dir);

  // fill level-0 dentry blocks, since it has only one bucket
  std::unordered_set<std::string> child_set;
  unsigned int child_count = 0;
  for (; child_count < kNrDentryInBlock * 2 - 2; ++child_count) {
    FileTester::CreateChild(test_dir.get(), S_IFDIR, std::to_string(child_count));
    child_set.insert(std::to_string(child_count));
  }

  // size should be as same as 2 pages
  ASSERT_EQ(test_dir->GetSize(), kBlockSize * 2);

  // at level 1, child will be devided into two buckets, depending on their hash value
  std::unordered_set<std::string> first_bucket_child;
  std::unordered_set<std::string> second_bucket_child;
  for (; child_count < kNrDentryInBlock * 3 - 2; ++child_count) {
    std::string name(std::to_string(child_count));
    FileTester::CreateChild(test_dir.get(), S_IFDIR, name);

    auto bucket_id = DentryHash(name) % 2;

    if (bucket_id == 0) {
      first_bucket_child.insert(name);
    } else {
      second_bucket_child.insert(name);
    }
  }

  // check level 1, bucket 0
  auto bidx = DirBlockIndex(1, 0, 0);
  FileTester::CheckChildrenInBlock(test_dir.get(), bidx, first_bucket_child);

  // delete all children in level 1, bucket 0
  for (auto iter : first_bucket_child) {
    FileTester::DeleteChild(test_dir.get(), iter);
  }
  std::unordered_set<std::string> empty_set;
  FileTester::CheckChildrenInBlock(test_dir.get(), bidx, empty_set);

  // check level 1, bucket 1
  bidx = DirBlockIndex(1, 0, 1);
  FileTester::CheckChildrenInBlock(test_dir.get(), bidx, second_bucket_child);

  // delete all children in level 1, bucket 1
  for (auto iter : second_bucket_child) {
    FileTester::DeleteChild(test_dir.get(), iter);
  }
  FileTester::CheckChildrenInBlock(test_dir.get(), bidx, empty_set);

  // Delete all children in level 0, then check empty dir
  for (auto iter : child_set) {
    FileTester::DeleteChild(test_dir.get(), iter);
  }
  FileTester::CheckChildrenInBlock(test_dir.get(), 0, empty_set);
}

TEST_F(DirectoryTest, MultiSlotDentry) {
  auto seed = testing::UnitTest::GetInstance()->random_seed();
  srand(seed);
  std::cout << "Random seed for DirTest.MultiSlotDentry: " << seed << std::endl;

  OpenVnode<Dir> test_dir = env_.CreateDir(root(), "test");
  ASSERT_TRUE(test_dir);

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

    FileTester::CreateChild(test_dir.get(), S_IFDIR, name);
    child_set.insert(name);

    slots_filled += slots;
  }

  // check only one dentry page
  ASSERT_EQ(test_dir->GetSize(), kBlockSize);

  // Check children are in first dentry page
  FileTester::CheckChildrenInBlock(test_dir.get(), 0, child_set);

  // New child with large name than slot, then new dentry page allocated
  std::unordered_set<std::string> child_second_page;
  unsigned int namelen = (kNrDentryInBlock - slots_filled) * kNameLen + 1;
  std::string name;
  do {
    name = FileTester::GetRandomName(namelen);
  } while (child_set.find(name) != child_set.end());

  FileTester::CreateChild(test_dir.get(), S_IFDIR, name);
  child_second_page.insert(name);

  ASSERT_EQ(test_dir->GetSize(), kBlockSize * 2);

  FileTester::CheckChildrenInBlock(test_dir.get(), 1, child_second_page);

  // Create new child that can be written in renaming slots in the first page,
  // then dentry will be written in the first page.
  namelen = (kNrDentryInBlock - slots_filled) * kNameLen;
  do {
    name = FileTester::GetRandomName(namelen);
  } while (child_set.find(name) != child_set.end() &&
           child_second_page.find(name) != child_second_page.end());

  FileTester::CreateChild(test_dir.get(), S_IFDIR, name);
  child_set.insert(name);

  FileTester::CheckChildrenInBlock(test_dir.get(), 0, child_set);

  // Delete all, and check empty dir
  child_set.merge(child_second_page);
  for (auto iter : child_set) {
    FileTester::DeleteChild(test_dir.get(), iter);
  }

  std::unordered_set<std::string> empty_set;
  FileTester::CheckChildrenInBlock(test_dir.get(), 0, empty_set);
}

TEST_F(DirectoryTest, SetDentryLevel1DoWriteAndRead) {
  OpenVnode<Dir> test_dir = env_.CreateDir(root(), "test");
  ASSERT_TRUE(test_dir);
  test_dir->SetDirLevel(1);
  ASSERT_EQ(test_dir->GetDirLevel(), 1);

  // test_dir has two buckets in level 0.
  std::unordered_set<std::string> child_set;
  unsigned int child_count = 0;

  std::unordered_set<std::string> first_bucket_child;
  std::unordered_set<std::string> second_bucket_child;
  for (; child_count < kNrDentryInBlock - 2; ++child_count) {
    std::string name(std::to_string(child_count));
    FileTester::CreateChild(test_dir.get(), S_IFDIR, name);

    auto bucket_id = DentryHash(name) % 2;

    if (bucket_id == 0) {
      first_bucket_child.insert(name);
    } else {
      second_bucket_child.insert(name);
    }
  }

  // check level 0, bucket 0
  auto bidx = DirBlockIndex(0, 1, 0);
  FileTester::CheckChildrenInBlock(test_dir.get(), bidx, first_bucket_child);

  // delete all children in level 0, bucket 0
  for (auto iter : first_bucket_child) {
    FileTester::DeleteChild(test_dir.get(), iter);
  }
  std::unordered_set<std::string> empty_set;
  FileTester::CheckChildrenInBlock(test_dir.get(), bidx, empty_set);

  // check level 0, bucket 1
  bidx = DirBlockIndex(0, 1, 1);
  FileTester::CheckChildrenInBlock(test_dir.get(), bidx, second_bucket_child);

  // delete all children in level 0, bucket 1
  for (auto iter : second_bucket_child) {
    FileTester::DeleteChild(test_dir.get(), iter);
  }
  FileTester::CheckChildrenInBlock(test_dir.get(), bidx, empty_set);
}

constexpr std::string_view kTestDirName = "dir";

// |kTestDirName| in the root directory and the file that is created last in it.
struct DirImage {
  nid_t dir_ino = 0;
  nid_t child_ino = 0;
  std::string child_name;
};

class DentryTest : public testing::TestWithParam<bool> {
 protected:
  // The tests leave an invalid directory entry on the device, so fsck does not run when |env_|
  // goes out of scope.
  DentryTest()
      : env_(TestEnvOptions{.fsck_on_exit = false}.SetMountOption(MountOption::kInlineDentry,
                                                                  IsInlineDir())) {}

  bool IsInlineDir() const { return GetParam(); }

  // It creates |kTestDirName|, and unmounts f2fs. When |fill_slots| is set, it creates files in
  // the directory until the last file takes the last slot of the inline directory or the first
  // dentry block. Otherwise, it creates a file. Every file name fits in a slot.
  void CreateImage(bool fill_slots, DirImage *out) {
    OpenVnode<Dir> dir = env_.CreateDir(env_.root(), kTestDirName);
    ASSERT_TRUE(dir);
    out->dir_ino = dir->GetKey();

    // The first two slots are for "." and "..".
    const size_t max_slots = IsInlineDir() ? dir->MaxInlineDentry() : kNrDentryInBlock;
    const size_t nchildren = fill_slots ? max_slots - 2 : 1;
    for (size_t i = 0; i < nchildren; ++i) {
      char name[kDentrySlotLen + 1];
      std::snprintf(name, sizeof(name), "child%03zu", i);
      OpenVnode<File> child = env_.CreateFile(*dir, name);
      ASSERT_TRUE(child);
      out->child_ino = child->GetKey();
      out->child_name = name;
    }
    ASSERT_EQ(dir->TestFlag(InodeInfoFlag::kInlineDentry), IsInlineDir());

    dir.Close();
    env_.Unmount();
  }

  // It sets the name length of the directory entry for |image.child_name| to |name_len| on
  // disk. It also sets the hash code of the entry to that of the name in the new length as
  // far as the name stays in the block, so the name length is the only field that can be
  // invalid. Then, it runs fsck.
  void SetNameLengthAndRunFsck(const DirImage &image, uint16_t name_len, zx_status_t *fsck_status) {
    FsckWorker fsck(env_.TakeDevice(), FsckOptions{.repair = false});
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
    env_.PutDevice(fsck.Destroy());
  }

  // It mounts f2fs, and gets the results of Dir::Lookup() for |image.child_name| and
  // Dir::Readdir() on |kTestDirName|.
  void LookupAndReaddir(const DirImage &image, zx_status_t *lookup_status,
                        zx_status_t *readdir_status) {
    env_.Mount();
    OpenVnode<Dir> dir = env_.OpenDir(env_.root(), kTestDirName);
    ASSERT_TRUE(dir);

    fbl::RefPtr<fs::Vnode> child;
    *lookup_status = dir->Lookup(image.child_name, &child);

    fs::VdirCookie cookie;
    // It is large enough to have every entry of a dentry block.
    auto dirents = std::make_unique<uint8_t[]>(kBlockSize * 2);
    size_t len = 0;
    *readdir_status = dir->Readdir(&cookie, dirents.get(), kBlockSize * 2, &len);
  }

  // It mounts f2fs, and sets the name length of the directory entry for |image.child_name| to
  // |name_len| in the page that keeps the entry after Dir::Lookup() puts the entry in
  // DirEntryCache. Then, it unlinks the child, and gets whether DirEntryCache still has
  // |image.child_name|.
  void UnlinkWithNameLength(const DirImage &image, uint16_t name_len, zx_status_t *unlink_status,
                            bool *in_cache) {
    env_.Mount();
    OpenVnode<Dir> dir = env_.OpenDir(env_.root(), kTestDirName);
    ASSERT_TRUE(dir);

    fbl::RefPtr<fs::Vnode> child;
    ASSERT_EQ(dir->Lookup(image.child_name, &child), ZX_OK);
    child = nullptr;
    ASSERT_TRUE(dir->GetDirEntryCache().IsElementInCache(image.child_name));
    {
      LockedPage page;
      if (IsInlineDir()) {
        // Inline entries stay in the inode block.
        ASSERT_EQ(env_.fs().GetNodeManager().GetNodePage(dir->Ino(), &page), ZX_OK);
      } else {
        zx::result dentry_page = dir->FindDataPage(0);
        ASSERT_TRUE(dentry_page.is_ok()) << dentry_page.status_string();
        page = std::move(*dentry_page);
      }
      ASSERT_NO_FATAL_FAILURE(SetNameLength(page->GetAddress<uint8_t>(), image, name_len));
    }
    *unlink_status = dir->Unlink(image.child_name, false);
    *in_cache = dir->GetDirEntryCache().IsElementInCache(image.child_name);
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

  F2fsTestEnv env_;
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
