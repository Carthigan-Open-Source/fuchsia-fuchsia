// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <array>
#include <string>
#include <string_view>
#include <unordered_set>
#include <utility>
#include <vector>

#include <gtest/gtest.h>

#include "src/storage/f2fs/f2fs.h"
#include "src/storage/f2fs/test/unit/test_env.h"
#include "unit_lib.h"

namespace f2fs {
namespace {

TEST(InlineDirTest, InlineDirCreation) {
  // Enable inline dir option
  F2fsTestEnv env(TestEnvOptions{}.SetMountOption(MountOption::kInlineDentry, 1));

  // Inline dir creation
  constexpr std::string_view kInlineDirName = "inline";
  TestDir inline_dir = env.root().CreateDir(kInlineDirName);
  ASSERT_TRUE(inline_dir);
  inline_dir.CheckInline();
  inline_dir.Close();

  // Disable inline dir option
  env.Unmount();
  ASSERT_EQ(env.mount_options().SetValue(MountOption::kInlineDentry, 0), ZX_OK);
  env.Mount();

  // Check if existing inline dir is still inline regardless of mount option
  inline_dir = env.root().OpenDir(kInlineDirName);
  ASSERT_TRUE(inline_dir);
  inline_dir.CheckInline();

  // However, newly created dir should be non-inline
  TestDir non_inline_dir = env.root().CreateDir("noninline");
  ASSERT_TRUE(non_inline_dir);
  non_inline_dir.CheckNotInline();
}

TEST(InlineDirTest, InlineDirConvert) {
  // Enable inline dir option
  F2fsTestEnv env(TestEnvOptions{}.SetMountOption(MountOption::kInlineDentry, 1));

  // Inline dir creation
  constexpr std::string_view kInlineDirName = "inline";
  TestDir inline_dir = env.root().CreateDir(kInlineDirName);
  ASSERT_TRUE(inline_dir);

  unsigned int child_count = 0;

  // Fill all slots of inline dentry
  // Since two dentry slots are already allocated for "." and "..", decrease 2 from kNrInlineDentry
  for (; child_count < inline_dir->MaxInlineDentry() - 2; ++child_count) {
    umode_t mode = child_count % 2 == 0 ? S_IFDIR : S_IFREG;
    inline_dir.CreateChild(mode, std::to_string(child_count));
  }

  // It should be inline
  inline_dir.CheckInline();
  inline_dir.Close();

  // Disable inline dir option
  env.Unmount();
  ASSERT_EQ(env.mount_options().SetValue(MountOption::kInlineDentry, 0), ZX_OK);
  env.Mount();

  // Check if existing inline dir is still inline regardless of mount option
  inline_dir = env.root().OpenDir(kInlineDirName);
  ASSERT_TRUE(inline_dir);
  inline_dir.CheckInline();

  // If one more dentry is added, it should be converted to non-inline dir
  umode_t mode = child_count % 2 == 0 ? S_IFDIR : S_IFREG;
  inline_dir.CreateChild(mode, std::to_string(child_count));

  inline_dir.CheckNotInline();
}

TEST(InlineDirTest, InlineDentryOps) {
  // Enable inline dir option
  F2fsTestEnv env(TestEnvOptions{}.SetMountOption(MountOption::kInlineDentry, 1));

  // Inline dir creation
  constexpr std::string_view kInlineDirName = "inline";
  TestDir inline_dir = env.root().CreateDir(kInlineDirName);
  ASSERT_TRUE(inline_dir);

  std::unordered_set<std::string> child_set = {"a", "b", "c", "d", "e"};

  for (auto iter : child_set) {
    inline_dir.CreateChild(S_IFDIR, iter);
  }
  inline_dir.CheckChildren(child_set);

  // remove "b" and "d"
  ASSERT_EQ(inline_dir->Unlink("b", true), ZX_OK);
  child_set.erase("b");
  ASSERT_EQ(inline_dir->Unlink("d", true), ZX_OK);
  child_set.erase("d");
  inline_dir.CheckChildren(child_set);

  // create "f" and "g"
  inline_dir.CreateChild(S_IFDIR, "f");
  child_set.insert("f");
  inline_dir.CreateChild(S_IFDIR, "g");
  child_set.insert("g");
  inline_dir.CheckChildren(child_set);

  // rename "g" to "h"
  ASSERT_EQ(inline_dir->Rename(fbl::RefPtr<Dir>(inline_dir.get()), "g", "h", true, true), ZX_OK);
  child_set.erase("g");
  child_set.insert("h");
  inline_dir.CheckChildren(child_set);

  // fill all inline dentry slots
  auto child_count = child_set.size();
  for (; child_count < inline_dir->MaxInlineDentry() - 2; ++child_count) {
    inline_dir.CreateChild(S_IFDIR, std::to_string(child_count));
    child_set.insert(std::to_string(child_count));
  }
  inline_dir.CheckChildren(child_set);

  // It should be inline
  inline_dir.CheckInline();

  // one more entry
  inline_dir.CreateChild(S_IFDIR, std::to_string(child_count));
  child_set.insert(std::to_string(child_count));
  inline_dir.CheckChildren(child_set);

  // It should be non inline
  inline_dir.CheckNotInline();
  inline_dir.Close();

  // Check dentry after remount
  env.Remount();

  inline_dir = env.root().OpenDir(kInlineDirName);
  ASSERT_TRUE(inline_dir);
  inline_dir.CheckNotInline();
  inline_dir.CheckChildren(child_set);
}

TEST(InlineDirTest, NestedInlineDirectories) {
  // There was a reported malfunction of inline-directories when the volume size is small.
  // This test evaluates such case.
  F2fsTestEnv env;

  TestDir parent_dir = env.root().CreateDir("alpha");
  ASSERT_TRUE(parent_dir);
  TestDir child_dir = parent_dir.CreateDir("bravo");
  ASSERT_TRUE(child_dir);
  TestFile child_file = child_dir.CreateFile("charlie");
  ASSERT_TRUE(child_file);

  char data[] = "Hello, world!";
  child_file.Append(data, sizeof(data));
}

TEST(InlineDirTest, InlineDirPino) {
  // Enable inline dir option
  F2fsTestEnv env(TestEnvOptions{}.SetMountOption(MountOption::kInlineDentry, 1));

  // Inline dir creation
  TestDir a_dir = env.root().CreateDir("a");
  ASSERT_TRUE(a_dir);
  ASSERT_EQ(a_dir->GetParentNid(), env.root()->Ino());

  TestDir b_dir = env.root().CreateDir("b");
  ASSERT_TRUE(b_dir);
  ASSERT_EQ(b_dir->GetParentNid(), env.root()->Ino());

  TestDir c_dir = a_dir.CreateDir("c");
  ASSERT_TRUE(c_dir);
  ASSERT_EQ(c_dir->GetParentNid(), a_dir->Ino());

  TestFile d1_file = a_dir.CreateFile("d");
  ASSERT_TRUE(d1_file);
  ASSERT_EQ(d1_file->GetParentNid(), a_dir->Ino());

  TestFile d2_file = b_dir.CreateFile("d");
  ASSERT_TRUE(d2_file);
  ASSERT_EQ(d2_file->GetParentNid(), b_dir->Ino());

  // rename "/a/c" to "/b/c" and "/a/d" to "/b/d"
  ASSERT_EQ(a_dir->Rename(fbl::RefPtr<Dir>(b_dir.get()), "c", "c", true, true), ZX_OK);
  ASSERT_EQ(a_dir->Rename(fbl::RefPtr<Dir>(b_dir.get()), "d", "d", false, false), ZX_OK);

  // Check i_pino of renamed directory
  ASSERT_EQ(c_dir->GetParentNid(), b_dir->Ino());
  ASSERT_EQ(d1_file->GetParentNid(), b_dir->Ino());

  d1_file.Close();
  d2_file.Close();
  c_dir.Close();
  b_dir.Close();
  a_dir.Close();

  env.Remount();

  b_dir = env.root().OpenDir("b");
  ASSERT_TRUE(b_dir);
  c_dir = b_dir.OpenDir("c");
  ASSERT_TRUE(c_dir);
  d1_file = b_dir.OpenFile("d");
  ASSERT_TRUE(d1_file);

  // Check i_pino of renamed directory
  ASSERT_EQ(c_dir->GetParentNid(), b_dir->Ino());
  ASSERT_EQ(d1_file->GetParentNid(), b_dir->Ino());
}

TEST(InlineDataTest, InlineRegFileTruncate) {
  srand(testing::UnitTest::GetInstance()->random_seed());

  F2fsTestEnv env;

  // Inline file creation
  constexpr std::string_view kInlineFileName = "inline";
  TestFile inline_file = env.root().CreateFile(kInlineFileName);
  ASSERT_TRUE(inline_file);

  inline_file->SetFlag(InodeInfoFlag::kInlineData);
  ASSERT_TRUE(inline_file->TestFlag(InodeInfoFlag::kInlineData));

  // Write until entire inline data space is written
  size_t target_size = inline_file->MaxInlineData() - 1;

  char w_buf[kBlockSize];
  char r_buf[kBlockSize];

  for (size_t i = 0; i < kBlockSize; ++i) {
    w_buf[i] = static_cast<char>(rand());
  }

  inline_file.AppendInline(w_buf, target_size);
  ASSERT_TRUE(inline_file->TestFlag(InodeInfoFlag::kInlineData));
  ASSERT_EQ(inline_file->GetSize(), target_size);

  // Truncate to reduced size, then verify
  target_size = inline_file->MaxInlineData() / 2;
  ASSERT_EQ(inline_file->Truncate(target_size), ZX_OK);
  ASSERT_TRUE(inline_file->TestFlag(InodeInfoFlag::kInlineData));
  ASSERT_EQ(inline_file->GetSize(), target_size);

  // Truncate to original size, then verify
  target_size = inline_file->MaxInlineData() - 1;

  for (size_t i = inline_file->MaxInlineData() / 2; i < kBlockSize; ++i) {
    w_buf[i] = 0;
  }

  ASSERT_EQ(inline_file->Truncate(target_size), ZX_OK);
  ASSERT_TRUE(inline_file->TestFlag(InodeInfoFlag::kInlineData));
  ASSERT_EQ(inline_file->GetSize(), target_size);

  // Truncate to more than inline data size, then verify
  target_size = kBlockSize;

  ASSERT_EQ(inline_file->Truncate(kBlockSize), ZX_OK);
  ASSERT_FALSE(inline_file->TestFlag(InodeInfoFlag::kInlineData));
  ASSERT_EQ(inline_file->GetSize(), target_size);

  inline_file.ReadAt(r_buf, target_size, 0);
  ASSERT_EQ(memcmp(r_buf, w_buf, target_size), 0);
  inline_file.Close();

  // Remount and verify
  env.Remount();

  inline_file = env.root().OpenFile(kInlineFileName);
  ASSERT_TRUE(inline_file);
  ASSERT_FALSE(inline_file->TestFlag(InodeInfoFlag::kInlineData));
  ASSERT_EQ(inline_file->GetSize(), target_size);

  inline_file.ReadAt(r_buf, target_size, 0);
  ASSERT_EQ(memcmp(r_buf, w_buf, target_size), 0);
}

TEST(InlineDataTest, DataExistFlag) {
  F2fsTestEnv env;

  // Inline file creation, then check if kDataExist flag is unset
  constexpr std::string_view kInlineFileName = "inline";
  TestFile inline_file = env.root().CreateFile(kInlineFileName);
  ASSERT_TRUE(inline_file);

  inline_file->SetFlag(InodeInfoFlag::kInlineData);
  ASSERT_TRUE(inline_file->TestFlag(InodeInfoFlag::kInlineData));
  ASSERT_FALSE(inline_file->TestFlag(InodeInfoFlag::kDataExist));

  // Write some data, then check if kDataExist flag is set
  constexpr std::string_view data_string = "hello";

  inline_file.AppendInline(data_string.data(), data_string.size());
  ASSERT_TRUE(inline_file->TestFlag(InodeInfoFlag::kInlineData));
  ASSERT_EQ(inline_file->GetSize(), data_string.size());
  ASSERT_TRUE(inline_file->TestFlag(InodeInfoFlag::kDataExist));

  // Truncate to non-zero size, then check if kDataExist flag is set
  ASSERT_EQ(inline_file->Truncate(data_string.size() / 2), ZX_OK);
  ASSERT_TRUE(inline_file->TestFlag(InodeInfoFlag::kInlineData));
  ASSERT_EQ(inline_file->GetSize(), data_string.size() / 2);
  ASSERT_TRUE(inline_file->TestFlag(InodeInfoFlag::kDataExist));

  // Truncate to zero size, then check if kDataExist flag is unset
  ASSERT_EQ(inline_file->Truncate(0), ZX_OK);
  ASSERT_TRUE(inline_file->TestFlag(InodeInfoFlag::kInlineData));
  ASSERT_EQ(inline_file->GetSize(), 0UL);
  ASSERT_FALSE(inline_file->TestFlag(InodeInfoFlag::kDataExist));

  // Write data again, then check if kDataExist flag is set
  inline_file.AppendInline(data_string.data(), data_string.size());
  ASSERT_TRUE(inline_file->TestFlag(InodeInfoFlag::kInlineData));
  ASSERT_EQ(inline_file->GetSize(), data_string.size());
  ASSERT_TRUE(inline_file->TestFlag(InodeInfoFlag::kDataExist));
  inline_file.Close();

  // Remount and check if KDataExist flag is still set
  env.Remount();

  inline_file = env.root().OpenFile(kInlineFileName);
  ASSERT_TRUE(inline_file);
  ASSERT_TRUE(inline_file->TestFlag(InodeInfoFlag::kInlineData));
  ASSERT_TRUE(inline_file->TestFlag(InodeInfoFlag::kDataExist));
}

// It makes a file that keeps |data| as inline data in the root directory, and unmounts f2fs. It
// gives the block address of the inode and the size of the inline area. It gives the offset of the
// inline area in the inode block too, when |out_inline_data_offset| is not null.
void CreateInlineFileAndUnmount(F2fsTestEnv &env, std::string_view name, std::string_view data,
                                block_t *out_inode_addr, size_t *out_max_inline_data,
                                size_t *out_inline_data_offset = nullptr) {
  TestFile file = env.root().CreateFile(name);
  ASSERT_TRUE(file);
  file->SetFlag(InodeInfoFlag::kInlineData);
  file.AppendInline(data.data(), data.size());
  ASSERT_EQ(file->GetSize(), data.size());
  const ino_t ino = file->Ino();
  *out_max_inline_data = file->MaxInlineData();
  if (out_inline_data_offset) {
    *out_inline_data_offset = file->InlineDataOffset();
  }
  file.Close();

  env.fs().SyncFs();
  NodeInfo node_info;
  ASSERT_EQ(env.fs().GetNodeManager().GetNodeInfo(ino, node_info), ZX_OK);
  *out_inode_addr = node_info.blk_addr;
  env.Unmount();
}

TEST(InlineDataTest, SizeOverInlineArea) {
  constexpr std::string_view kName = "inline";
  constexpr std::string_view kData = "hello";
  // An inode can keep inline data as long as its size is not bigger than the inline area.
  for (const bool valid : {true, false}) {
    F2fsTestEnv env({.fsck_on_exit = false});
    block_t inode_addr = 0;
    size_t max_inline_data = 0;
    ASSERT_NO_FATAL_FAILURE(
        CreateInlineFileAndUnmount(env, kName, kData, &inode_addr, &max_inline_data));

    BlockBuffer<Node> node;
    ASSERT_EQ(env.device().Readblk(inode_addr, node.get()), ZX_OK);
    ASSERT_TRUE(node->i.i_inline & kInlineData);
    ASSERT_EQ(node->i.i_size, kData.size());
    node->i.i_size = max_inline_data + (valid ? 0 : 1);
    ASSERT_EQ(env.device().Writeblk(inode_addr, node.get()), ZX_OK);

    ASSERT_EQ(env.Fsck() == ZX_OK, valid);
    env.Mount();
    fbl::RefPtr<fs::Vnode> vnode;
    ASSERT_EQ(env.root()->Lookup(kName, &vnode), valid ? ZX_OK : ZX_ERR_IO_DATA_INTEGRITY);
  }
}

TEST(InlineDataTest, SizeOverInlineAreaWithBlocks) {
  constexpr std::string_view kName = "inline";
  constexpr std::string_view kData = "hello";
  F2fsTestEnv env({.fsck_on_exit = false});
  block_t inode_addr = 0;
  size_t max_inline_data = 0;
  ASSERT_NO_FATAL_FAILURE(
      CreateInlineFileAndUnmount(env, kName, kData, &inode_addr, &max_inline_data));

  // f2fs does not check the size of an inode that has a block besides the inode block.
  BlockBuffer<Node> node;
  ASSERT_EQ(env.device().Readblk(inode_addr, node.get()), ZX_OK);
  ASSERT_EQ(node->i.i_blocks, 1U);
  node->i.i_blocks = 2;
  node->i.i_size = kBlockSize;
  ASSERT_EQ(env.device().Writeblk(inode_addr, node.get()), ZX_OK);

  env.Mount();
  TestFile file = env.root().OpenFile(kName);
  ASSERT_TRUE(file);
  ASSERT_TRUE(file->TestFlag(InodeInfoFlag::kInlineData));
  ASSERT_EQ(file->GetSize(), kBlockSize);

  // It reads the inline data from the inline area only.
  uint8_t expected[kBlockSize] = {};
  std::memcpy(expected, kData.data(), kData.size());
  uint8_t buffer[kBlockSize];
  file.ReadAt(buffer, sizeof(buffer), 0);
  ASSERT_FALSE(file->TestFlag(InodeInfoFlag::kInlineData));
  ASSERT_EQ(std::memcmp(buffer, expected, sizeof(buffer)), 0);
}

TEST(InlineDataTest, TruncateWithSizeOverInlineArea) {
  constexpr std::string_view kName = "inline";
  constexpr std::string_view kData = "hello";
  // The inode block has the bytes of the first size from the inline area, and it does not have
  // those of the second size.
  for (const bool in_block : {true, false}) {
    F2fsTestEnv env({.fsck_on_exit = false});
    block_t inode_addr = 0;
    size_t max_inline_data = 0;
    size_t inline_data_offset = 0;
    ASSERT_NO_FATAL_FAILURE(CreateInlineFileAndUnmount(env, kName, kData, &inode_addr,
                                                       &max_inline_data, &inline_data_offset));

    // f2fs does not check the size of an inode that has a block besides the inode block.
    BlockBuffer<Node> node;
    ASSERT_EQ(env.device().Readblk(inode_addr, node.get()), ZX_OK);
    node->i.i_blocks = 2;
    node->i.i_size = in_block ? kBlockSize - inline_data_offset : kBlockSize;
    ASSERT_EQ(env.device().Writeblk(inode_addr, node.get()), ZX_OK);

    env.Mount();
    TestFile file = env.root().OpenFile(kName);
    ASSERT_TRUE(file);
    ASSERT_TRUE(file->TestFlag(InodeInfoFlag::kInlineData));
    ASSERT_GT(file->GetSize(), max_inline_data);

    // It zeroes the inline data, and no bytes after the inline area.
    ASSERT_EQ(file->Truncate(0), ZX_OK);
    LockedPage ipage;
    ASSERT_EQ(env.fs().GetNodeManager().GetNodePage(file->Ino(), &ipage), ZX_OK);
    const uint8_t zero[kData.size()] = {};
    ASSERT_EQ(std::memcmp(ipage->GetAddress<uint8_t>() + inline_data_offset, zero, sizeof(zero)),
              0);
    const NodeFooter &footer = ipage->GetAddress<Node>()->footer;
    ASSERT_EQ(footer.ino, file->Ino());
    ASSERT_EQ(footer.nid, file->Ino());
  }
}

TEST(InlineXattrTest, InlineXattr) {
  // Enable inline xattr option
  F2fsTestEnv env(TestEnvOptions{}.SetMountOption(MountOption::kInlineXattr, 1));

  // Inline xattr file creation
  constexpr std::string_view kFileName = "inline";
  TestFile test_file = env.root().CreateFile(kFileName);
  ASSERT_TRUE(test_file);

  ASSERT_TRUE(test_file->TestFlag(InodeInfoFlag::kInlineXattr));

  // Set xattr
  constexpr uint8_t kNameLen = 4;
  constexpr uint16_t kValueSize = 32;
  std::vector<std::pair<std::string, std::array<uint8_t, kValueSize>>> xattrs;

  XattrEntryInfo sample_info{.name_index = 0, .name_len = kNameLen, .value_size = kValueSize};

  // Set xattr within inline xattr area, until just before xattr block is allocated
  uint8_t inline_xattr_count = (kInlineXattrAddrs - kXattrHeaderSlots) / sample_info.Slots();
  for (uint8_t i = 0; i < inline_xattr_count; ++i) {
    std::string name;
    for (uint8_t j = 0; j < kNameLen; ++j) {
      name.push_back(static_cast<std::string::value_type>('a' + i));
    }

    std::array<uint8_t, kValueSize> value;
    value.fill(i + 1);

    ASSERT_EQ(test_file->SetExtendedAttribute(XattrIndex::kUser, name, value, XattrOption::kNone),
              ZX_OK);

    xattrs.emplace_back(name, value);
  }

  // Check if xattr block is not yet allocated
  ASSERT_EQ(test_file->XattrNid(), 0U);

  // Add one more xattr, then xattr block is allocated
  std::string name = "last";
  std::array<uint8_t, kValueSize> value;
  value.fill(1);
  ASSERT_EQ(test_file->SetExtendedAttribute(XattrIndex::kUser, name, value, XattrOption::kNone),
            ZX_OK);

  xattrs.emplace_back(name, value);
  ASSERT_NE(test_file->XattrNid(), 0U);

  // Get and verify
  std::array<uint8_t, kMaxXattrValueLength> buf;
  for (auto &xattr : xattrs) {
    buf.fill(0);
    zx::result<size_t> result =
        test_file->GetExtendedAttribute(XattrIndex::kUser, xattr.first, buf);
    ASSERT_TRUE(result.is_ok());
    ASSERT_EQ(*result, xattr.second.size());
    ASSERT_EQ(std::memcmp(buf.data(), xattr.second.data(), *result), 0);
  }
  test_file.Close();

  env.Remount();

  test_file = env.root().OpenFile(kFileName);
  ASSERT_TRUE(test_file);
  ASSERT_TRUE(test_file->TestFlag(InodeInfoFlag::kInlineXattr));

  // Get and verify
  for (auto &xattr : xattrs) {
    buf.fill(0);
    zx::result<size_t> result =
        test_file->GetExtendedAttribute(XattrIndex::kUser, xattr.first, buf);
    ASSERT_TRUE(result.is_ok());
    ASSERT_EQ(*result, xattr.second.size());
    ASSERT_EQ(std::memcmp(buf.data(), xattr.second.data(), *result), 0);
  }
}

}  // namespace
}  // namespace f2fs
