// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fcntl.h>

#include <iomanip>
#include <optional>
#include <sstream>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>
#include <safemath/checked_math.h>
#include <safemath/safe_conversions.h>
#include <zstd/zstd.h>

#include "src/storage/f2fs/f2fs.h"
#include "src/storage/f2fs/test/unit/test_env.h"
#include "src/storage/f2fs/test/unit/unit_lib.h"
#include "src/storage/f2fs/vnode.h"

namespace f2fs {
namespace {

// A fixture that mounts f2fs on a device with an image. The image is a zstd-compressed file in
// "pkg/data".
class ImageTest : public testing::Test {
 protected:
  explicit ImageTest(std::string image_file) : image_file_(std::move(image_file)) {}

  void SetUp() override {
    zx::result device = F2fsTestEnv::CreateDevice(
        TestEnvOptions{.block_count = kSectorCount100MiB, .supports_trim = false});
    ASSERT_TRUE(device.is_ok()) << device.status_string();
    ASSERT_NO_FATAL_FAILURE(WriteImage(**device));
    env_.emplace(std::move(*device), TestEnvOptions{.mount = false});
    ASSERT_EQ(env_->Fsck(), ZX_OK);
    env_->Mount();
  }

  const TestDir &root() {
    ZX_ASSERT(env_);
    return env_->root();
  }

 private:
  // It writes the image over the whole device.
  void WriteImage(BcacheMapper &device) {
    std::string file = "pkg/data/" + image_file_;
    auto fd = fbl::unique_fd(open(file.data(), O_RDONLY));
    ASSERT_TRUE(fd.is_valid());

    struct stat s;
    ASSERT_EQ(fstat(fd.get(), &s), 0);
    ASSERT_GT(s.st_size, 0);

    size_t compressed_size = safemath::checked_cast<size_t>(s.st_size);
    auto compressed = std::make_unique<char[]>(compressed_size);
    size_t iter = 0;
    while (iter < compressed_size) {
      ssize_t cur = read(fd.get(), &compressed[iter], compressed_size - iter);
      ASSERT_GT(cur, 0);
      iter += safemath::checked_cast<size_t>(cur);
    }

    size_t uncompressed_size =
        safemath::CheckMul<size_t>(kSectorCount100MiB, kDefaultSectorSize).ValueOrDie();
    auto uncompressed = std::make_unique<char[]>(uncompressed_size);
    size_t decompressed_size =
        ZSTD_decompress(uncompressed.get(), uncompressed_size, compressed.get(), compressed_size);
    ASSERT_FALSE(ZSTD_isError(decompressed_size)) << ZSTD_getErrorName(decompressed_size);
    ASSERT_EQ(decompressed_size, uncompressed_size);

    for (uint32_t i = 0; i < uncompressed_size / device.BlockSize(); ++i) {
      size_t offset = safemath::CheckMul<size_t>(i, device.BlockSize()).ValueOrDie();
      ASSERT_EQ(device.Writeblk(i, uncompressed.get() + offset), ZX_OK);
    }
  }

  const std::string image_file_;
  std::optional<F2fsTestEnv> env_;
};

class DirectoryTest : public ImageTest {
 protected:
  DirectoryTest() : ImageTest("directory_test.img.zst") {}
};

TEST_F(DirectoryTest, Directory) {
  fbl::RefPtr<fs::Vnode> vnode;
  TestDir test_dir = root().OpenDir("depth");
  ASSERT_TRUE(test_dir);

  constexpr int kDirDepth = 60;

  // From "depth", recursively find directories from "0" to "59"
  for (int depth = 0; depth < kDirDepth; ++depth) {
    TestDir child = test_dir.OpenDir(std::to_string(depth));
    ASSERT_TRUE(child);
    test_dir = std::move(child);
  }

  // Directory "60" should not be exist
  ASSERT_EQ(test_dir->Lookup(std::to_string(kDirDepth), &vnode), ZX_ERR_NOT_FOUND);

  test_dir.Close();

  // "width" should contain "0", "1", ..., "19", "120", "121", ..., "139"
  test_dir = root().OpenDir("width");
  ASSERT_TRUE(test_dir);

  for (int i = 0; i <= 19; ++i) {
    fbl::RefPtr<fs::Vnode> child_vnode;
    ASSERT_EQ(test_dir->Lookup(std::to_string(i), &child_vnode), ZX_OK);
  }
  for (int i = 120; i <= 139; ++i) {
    fbl::RefPtr<fs::Vnode> child_vnode;
    ASSERT_EQ(test_dir->Lookup(std::to_string(i), &child_vnode), ZX_OK);
  }

  // "width" should not contain "20", "21", ..., "59"
  for (int i = 20; i <= 59; ++i) {
    fbl::RefPtr<fs::Vnode> child_vnode;
    ASSERT_EQ(test_dir->Lookup(std::to_string(i), &vnode), ZX_ERR_NOT_FOUND);
  }
}

class FileTest : public ImageTest {
 protected:
  FileTest() : ImageTest("file_test.img.zst") {}
};

TEST_F(FileTest, File) {
  fbl::RefPtr<fs::Vnode> vnode;

  // File "file_write" has 64KB of data.
  TestFile test_file = root().OpenFile("file_write");
  ASSERT_TRUE(test_file);
  ASSERT_EQ(test_file->GetSize(), static_cast<size_t>(64 * 1024));

  auto r_buf = std::make_unique<char[]>(kBlockSize);
  auto verify = std::make_unique<char[]>(kBlockSize);
  for (uint32_t i = 0; i < 64 * 1024 / kBlockSize; ++i) {
    memset(verify.get(), static_cast<char>(i % 256), kBlockSize);
    test_file.ReadAt(r_buf.get(), kBlockSize, kBlockSize * i);
    ASSERT_EQ(memcmp(r_buf.get(), verify.get(), kBlockSize), 0);
  }

  test_file.Close();

  // File "file_truncate" has zero-filled 16KB data.
  test_file = root().OpenFile("file_truncate");
  ASSERT_TRUE(test_file);
  ASSERT_EQ(test_file->GetSize(), static_cast<size_t>(16 * 1024));

  memset(verify.get(), 0, kBlockSize);
  for (uint32_t i = 0; i < 16 * 1024 / kBlockSize; ++i) {
    test_file.ReadAt(r_buf.get(), kBlockSize, kBlockSize * i);
    ASSERT_EQ(memcmp(r_buf.get(), verify.get(), kBlockSize), 0);
  }

  test_file.Close();

  // File "file_truncate_shrink" has 16KB of data.
  test_file = root().OpenFile("file_truncate_shrink");
  ASSERT_TRUE(test_file);
  ASSERT_EQ(test_file->GetSize(), static_cast<size_t>(16 * 1024));

  for (uint32_t i = 0; i < 16 * 1024 / kBlockSize; ++i) {
    memset(verify.get(), static_cast<char>(i % 256), kBlockSize);
    test_file.ReadAt(r_buf.get(), kBlockSize, kBlockSize * i);
    ASSERT_EQ(memcmp(r_buf.get(), verify.get(), kBlockSize), 0);
  }

  test_file.Close();

  // File "file_exceed" has 7KB of data.
  test_file = root().OpenFile("file_exceed");
  ASSERT_TRUE(test_file);
  ASSERT_EQ(test_file->GetSize(), static_cast<size_t>(7 * 1024));

  memset(verify.get(), 0, kBlockSize);
  memset(verify.get(), 1, 2 * 1024);
  {
    size_t actual;
    // Read 4KB from 5KB offset, then only 2KB should be read
    ASSERT_EQ(test_file.Read(r_buf.get(), kBlockSize, kBlockSize + 1024, &actual), ZX_OK);
    ASSERT_EQ(actual, static_cast<size_t>(2 * 1024));
  }
  ASSERT_EQ(memcmp(r_buf.get(), verify.get(), 2 * 1024), 0);

  test_file.Close();

  // File "file_rename" should not be exist while file "renamed_file" is exist
  {
    fbl::RefPtr<fs::Vnode> vn = nullptr;
    ASSERT_EQ(root()->Lookup("file_rename", &vn), ZX_ERR_NOT_FOUND);
  }
  ASSERT_EQ(root()->Lookup("renamed_file", &vnode), ZX_OK);

  // File "file_fallocate" has zero-filled 64KB data.
  test_file = root().OpenFile("file_fallocate");
  ASSERT_TRUE(test_file);
  ASSERT_EQ(test_file->GetSize(), static_cast<size_t>(64 * 1024));

  memset(verify.get(), 0, kBlockSize);
  for (uint32_t i = 0; i < 64 * 1024 / kBlockSize; ++i) {
    test_file.ReadAt(r_buf.get(), kBlockSize, kBlockSize * i);
    ASSERT_EQ(memcmp(r_buf.get(), verify.get(), kBlockSize), 0);
  }

  test_file.Close();

  // File "file_fallocate_hole" has 64KB of data, with zero-filled hole from offset 8KB to 16KB.
  test_file = root().OpenFile("file_fallocate_hole");
  ASSERT_TRUE(test_file);
  ASSERT_EQ(test_file->GetSize(), static_cast<size_t>(64 * 1024));

  for (uint32_t i = 0; i < 64 * 1024 / kBlockSize; ++i) {
    if (i == 2 || i == 3) {  // zero fill for punch hole range
      memset(verify.get(), 0, kBlockSize);
    } else {
      memset(verify.get(), static_cast<char>(i % 256), kBlockSize);
    }
    test_file.ReadAt(r_buf.get(), kBlockSize, kBlockSize * i);
    ASSERT_EQ(memcmp(r_buf.get(), verify.get(), kBlockSize), 0);
  }

  test_file.Close();

  // Files "filemode_xxx" have filemode from 000 to 777
  for (uint32_t i = 0; i <= 0777; ++i) {
    std::ostringstream oss;
    oss << std::setfill('0') << std::setw(3) << std::oct << i;
    std::string filename = "filemode_" + oss.str();

    test_file = root().OpenFile(filename);
    ASSERT_TRUE(test_file);

    zx::result<fs::VnodeAttributes> result = test_file->GetAttributes();
    ASSERT_TRUE(result.is_ok());
    ASSERT_TRUE(result->mode.has_value());
    ASSERT_EQ(*result->mode & 0777, i);

    test_file.Close();
  }
}

class InlineTest : public ImageTest {
 protected:
  InlineTest() : ImageTest("inline_test.img.zst") {}
};

TEST_F(InlineTest, Inline) {
  // Check both |InlineFile| and |DataExist| flags are set
  TestFile test_file = root().OpenFile("inline_file");
  ASSERT_TRUE(test_file);
  ASSERT_TRUE(test_file->TestFlag(InodeInfoFlag::kInlineData));
  ASSERT_TRUE(test_file->TestFlag(InodeInfoFlag::kDataExist));
  test_file.Close();

  // For an empty inline file, check |InlineFile| flag is set and |DataExist| flag is unset
  test_file = root().OpenFile("inline_file_empty");
  ASSERT_TRUE(test_file);
  ASSERT_TRUE(test_file->TestFlag(InodeInfoFlag::kInlineData));
  ASSERT_FALSE(test_file->TestFlag(InodeInfoFlag::kDataExist));
  test_file.Close();

  // Check if children of inline directory are available
  TestDir test_dir = root().OpenDir("inline_dir");
  ASSERT_TRUE(test_dir);
  test_dir.CheckInline();
  std::unordered_set<std::string> children_set = {"a", "b", "c"};
  test_dir.CheckChildren(children_set);
}

}  // namespace
}  // namespace f2fs
