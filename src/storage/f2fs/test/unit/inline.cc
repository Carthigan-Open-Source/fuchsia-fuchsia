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
  OpenVnode<Dir> inline_dir = env.CreateDir(env.root(), kInlineDirName);
  ASSERT_TRUE(inline_dir);
  FileTester::CheckInlineDir(inline_dir.get());
  inline_dir.Close();

  // Disable inline dir option
  env.Unmount();
  ASSERT_EQ(env.mount_options().SetValue(MountOption::kInlineDentry, 0), ZX_OK);
  env.Mount();

  // Check if existing inline dir is still inline regardless of mount option
  inline_dir = env.OpenDir(env.root(), kInlineDirName);
  ASSERT_TRUE(inline_dir);
  FileTester::CheckInlineDir(inline_dir.get());

  // However, newly created dir should be non-inline
  OpenVnode<Dir> non_inline_dir = env.CreateDir(env.root(), "noninline");
  ASSERT_TRUE(non_inline_dir);
  FileTester::CheckNonInlineDir(non_inline_dir.get());
}

TEST(InlineDirTest, InlineDirConvert) {
  // Enable inline dir option
  F2fsTestEnv env(TestEnvOptions{}.SetMountOption(MountOption::kInlineDentry, 1));

  // Inline dir creation
  constexpr std::string_view kInlineDirName = "inline";
  OpenVnode<Dir> inline_dir = env.CreateDir(env.root(), kInlineDirName);
  ASSERT_TRUE(inline_dir);

  unsigned int child_count = 0;

  // Fill all slots of inline dentry
  // Since two dentry slots are already allocated for "." and "..", decrease 2 from kNrInlineDentry
  for (; child_count < inline_dir->MaxInlineDentry() - 2; ++child_count) {
    umode_t mode = child_count % 2 == 0 ? S_IFDIR : S_IFREG;
    FileTester::CreateChild(inline_dir.get(), mode, std::to_string(child_count));
  }

  // It should be inline
  FileTester::CheckInlineDir(inline_dir.get());
  inline_dir.Close();

  // Disable inline dir option
  env.Unmount();
  ASSERT_EQ(env.mount_options().SetValue(MountOption::kInlineDentry, 0), ZX_OK);
  env.Mount();

  // Check if existing inline dir is still inline regardless of mount option
  inline_dir = env.OpenDir(env.root(), kInlineDirName);
  ASSERT_TRUE(inline_dir);
  FileTester::CheckInlineDir(inline_dir.get());

  // If one more dentry is added, it should be converted to non-inline dir
  umode_t mode = child_count % 2 == 0 ? S_IFDIR : S_IFREG;
  FileTester::CreateChild(inline_dir.get(), mode, std::to_string(child_count));

  FileTester::CheckNonInlineDir(inline_dir.get());
}

TEST(InlineDirTest, InlineDentryOps) {
  // Enable inline dir option
  F2fsTestEnv env(TestEnvOptions{}.SetMountOption(MountOption::kInlineDentry, 1));

  // Inline dir creation
  constexpr std::string_view kInlineDirName = "inline";
  OpenVnode<Dir> inline_dir = env.CreateDir(env.root(), kInlineDirName);
  ASSERT_TRUE(inline_dir);

  std::unordered_set<std::string> child_set = {"a", "b", "c", "d", "e"};

  for (auto iter : child_set) {
    FileTester::CreateChild(inline_dir.get(), S_IFDIR, iter);
  }
  FileTester::CheckChildrenFromReaddir(inline_dir.get(), child_set);

  // remove "b" and "d"
  ASSERT_EQ(inline_dir->Unlink("b", true), ZX_OK);
  child_set.erase("b");
  ASSERT_EQ(inline_dir->Unlink("d", true), ZX_OK);
  child_set.erase("d");
  FileTester::CheckChildrenFromReaddir(inline_dir.get(), child_set);

  // create "f" and "g"
  FileTester::CreateChild(inline_dir.get(), S_IFDIR, "f");
  child_set.insert("f");
  FileTester::CreateChild(inline_dir.get(), S_IFDIR, "g");
  child_set.insert("g");
  FileTester::CheckChildrenFromReaddir(inline_dir.get(), child_set);

  // rename "g" to "h"
  ASSERT_EQ(inline_dir->Rename(fbl::RefPtr<Dir>(inline_dir.get()), "g", "h", true, true), ZX_OK);
  child_set.erase("g");
  child_set.insert("h");
  FileTester::CheckChildrenFromReaddir(inline_dir.get(), child_set);

  // fill all inline dentry slots
  auto child_count = child_set.size();
  for (; child_count < inline_dir->MaxInlineDentry() - 2; ++child_count) {
    FileTester::CreateChild(inline_dir.get(), S_IFDIR, std::to_string(child_count));
    child_set.insert(std::to_string(child_count));
  }
  FileTester::CheckChildrenFromReaddir(inline_dir.get(), child_set);

  // It should be inline
  FileTester::CheckInlineDir(inline_dir.get());

  // one more entry
  FileTester::CreateChild(inline_dir.get(), S_IFDIR, std::to_string(child_count));
  child_set.insert(std::to_string(child_count));
  FileTester::CheckChildrenFromReaddir(inline_dir.get(), child_set);

  // It should be non inline
  FileTester::CheckNonInlineDir(inline_dir.get());
  inline_dir.Close();

  // Check dentry after remount
  env.Remount();

  inline_dir = env.OpenDir(env.root(), kInlineDirName);
  ASSERT_TRUE(inline_dir);
  FileTester::CheckNonInlineDir(inline_dir.get());
  FileTester::CheckChildrenFromReaddir(inline_dir.get(), child_set);
}

TEST(InlineDirTest, NestedInlineDirectories) {
  // There was a reported malfunction of inline-directories when the volume size is small.
  // This test evaluates such case.
  F2fsTestEnv env;

  OpenVnode<Dir> parent_dir = env.CreateDir(env.root(), "alpha");
  ASSERT_TRUE(parent_dir);
  OpenVnode<Dir> child_dir = env.CreateDir(*parent_dir, "bravo");
  ASSERT_TRUE(child_dir);
  OpenVnode<File> child_file = env.CreateFile(*child_dir, "charlie");
  ASSERT_TRUE(child_file);

  char data[] = "Hello, world!";
  FileTester::AppendToFile(child_file.get(), data, sizeof(data));
}

TEST(InlineDirTest, InlineDirPino) {
  // Enable inline dir option
  F2fsTestEnv env(TestEnvOptions{}.SetMountOption(MountOption::kInlineDentry, 1));

  // Inline dir creation
  OpenVnode<Dir> a_dir = env.CreateDir(env.root(), "a");
  ASSERT_TRUE(a_dir);
  ASSERT_EQ(a_dir->GetParentNid(), env.root().Ino());

  OpenVnode<Dir> b_dir = env.CreateDir(env.root(), "b");
  ASSERT_TRUE(b_dir);
  ASSERT_EQ(b_dir->GetParentNid(), env.root().Ino());

  OpenVnode<Dir> c_dir = env.CreateDir(*a_dir, "c");
  ASSERT_TRUE(c_dir);
  ASSERT_EQ(c_dir->GetParentNid(), a_dir->Ino());

  OpenVnode<File> d1_file = env.CreateFile(*a_dir, "d");
  ASSERT_TRUE(d1_file);
  ASSERT_EQ(d1_file->GetParentNid(), a_dir->Ino());

  OpenVnode<File> d2_file = env.CreateFile(*b_dir, "d");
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

  b_dir = env.OpenDir(env.root(), "b");
  ASSERT_TRUE(b_dir);
  c_dir = env.OpenDir(*b_dir, "c");
  ASSERT_TRUE(c_dir);
  d1_file = env.OpenFile(*b_dir, "d");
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
  OpenVnode<File> inline_file = env.CreateFile(env.root(), kInlineFileName);
  ASSERT_TRUE(inline_file);

  inline_file->SetFlag(InodeInfoFlag::kInlineData);
  FileTester::CheckInlineFile(inline_file.get());

  // Write until entire inline data space is written
  size_t target_size = inline_file->MaxInlineData() - 1;

  char w_buf[kBlockSize];
  char r_buf[kBlockSize];

  for (size_t i = 0; i < kBlockSize; ++i) {
    w_buf[i] = static_cast<char>(rand());
  }

  FileTester::AppendToInline(inline_file.get(), w_buf, target_size);
  FileTester::CheckInlineFile(inline_file.get());
  ASSERT_EQ(inline_file->GetSize(), target_size);

  // Truncate to reduced size, then verify
  target_size = inline_file->MaxInlineData() / 2;
  ASSERT_EQ(inline_file->Truncate(target_size), ZX_OK);
  FileTester::CheckInlineFile(inline_file.get());
  ASSERT_EQ(inline_file->GetSize(), target_size);

  // Truncate to original size, then verify
  target_size = inline_file->MaxInlineData() - 1;

  for (size_t i = inline_file->MaxInlineData() / 2; i < kBlockSize; ++i) {
    w_buf[i] = 0;
  }

  ASSERT_EQ(inline_file->Truncate(target_size), ZX_OK);
  FileTester::CheckInlineFile(inline_file.get());
  ASSERT_EQ(inline_file->GetSize(), target_size);

  // Truncate to more than inline data size, then verify
  target_size = kBlockSize;

  ASSERT_EQ(inline_file->Truncate(kBlockSize), ZX_OK);
  FileTester::CheckNonInlineFile(inline_file.get());
  ASSERT_EQ(inline_file->GetSize(), target_size);

  FileTester::ReadFromFile(inline_file.get(), r_buf, target_size, 0);
  ASSERT_EQ(memcmp(r_buf, w_buf, target_size), 0);
  inline_file.Close();

  // Remount and verify
  env.Remount();

  inline_file = env.OpenFile(env.root(), kInlineFileName);
  ASSERT_TRUE(inline_file);
  FileTester::CheckNonInlineFile(inline_file.get());
  ASSERT_EQ(inline_file->GetSize(), target_size);

  FileTester::ReadFromFile(inline_file.get(), r_buf, target_size, 0);
  ASSERT_EQ(memcmp(r_buf, w_buf, target_size), 0);
}

TEST(InlineDataTest, DataExistFlag) {
  F2fsTestEnv env;

  // Inline file creation, then check if kDataExist flag is unset
  constexpr std::string_view kInlineFileName = "inline";
  OpenVnode<File> inline_file = env.CreateFile(env.root(), kInlineFileName);
  ASSERT_TRUE(inline_file);

  inline_file->SetFlag(InodeInfoFlag::kInlineData);
  FileTester::CheckInlineFile(inline_file.get());
  FileTester::CheckDataExistFlagUnset(inline_file.get());

  // Write some data, then check if kDataExist flag is set
  constexpr std::string_view data_string = "hello";

  FileTester::AppendToInline(inline_file.get(), data_string.data(), data_string.size());
  FileTester::CheckInlineFile(inline_file.get());
  ASSERT_EQ(inline_file->GetSize(), data_string.size());
  FileTester::CheckDataExistFlagSet(inline_file.get());

  // Truncate to non-zero size, then check if kDataExist flag is set
  ASSERT_EQ(inline_file->Truncate(data_string.size() / 2), ZX_OK);
  FileTester::CheckInlineFile(inline_file.get());
  ASSERT_EQ(inline_file->GetSize(), data_string.size() / 2);
  FileTester::CheckDataExistFlagSet(inline_file.get());

  // Truncate to zero size, then check if kDataExist flag is unset
  ASSERT_EQ(inline_file->Truncate(0), ZX_OK);
  FileTester::CheckInlineFile(inline_file.get());
  ASSERT_EQ(inline_file->GetSize(), 0UL);
  FileTester::CheckDataExistFlagUnset(inline_file.get());

  // Write data again, then check if kDataExist flag is set
  FileTester::AppendToInline(inline_file.get(), data_string.data(), data_string.size());
  FileTester::CheckInlineFile(inline_file.get());
  ASSERT_EQ(inline_file->GetSize(), data_string.size());
  FileTester::CheckDataExistFlagSet(inline_file.get());
  inline_file.Close();

  // Remount and check if KDataExist flag is still set
  env.Remount();

  inline_file = env.OpenFile(env.root(), kInlineFileName);
  ASSERT_TRUE(inline_file);
  FileTester::CheckInlineFile(inline_file.get());
  FileTester::CheckDataExistFlagSet(inline_file.get());
}

TEST(InlineXattrTest, InlineXattr) {
  // Enable inline xattr option
  F2fsTestEnv env(TestEnvOptions{}.SetMountOption(MountOption::kInlineXattr, 1));

  // Inline xattr file creation
  constexpr std::string_view kFileName = "inline";
  OpenVnode<File> test_file = env.CreateFile(env.root(), kFileName);
  ASSERT_TRUE(test_file);

  FileTester::CheckInlineXattr(test_file.get());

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

  test_file = env.OpenFile(env.root(), kFileName);
  ASSERT_TRUE(test_file);
  FileTester::CheckInlineXattr(test_file.get());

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
