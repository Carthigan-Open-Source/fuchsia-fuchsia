// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <atomic>

#include <gtest/gtest.h>

#include "src/storage/f2fs/f2fs.h"
#include "src/storage/f2fs/test/unit/test_env.h"
#include "src/storage/lib/block_client/cpp/fake_block_device.h"
#include "unit_lib.h"

namespace f2fs {
namespace {

using MultiThreads = F2fsTest;

class MultiThreadsWithLFS : public F2fsTest, public testing::WithParamInterface<bool> {
 protected:
  MultiThreadsWithLFS()
      : F2fsTest(TestEnvOptions{}.SetMountOption(MountOption::kForceLfs, GetParam())) {}
};

TEST_P(MultiThreadsWithLFS, Truncate) {
  zx::result test_file = root()->Create("test2", fs::CreationType::kFile);
  ASSERT_TRUE(test_file.is_ok()) << test_file.status_string();
  {
    TestFile vn(fbl::RefPtr<File>::Downcast(*std::move(test_file)));

    constexpr int kNTry = 1000;
    uint8_t buf[kBlockSize * 2] = {1};
    vn.Append(buf, sizeof(buf));
    std::thread writer = std::thread([&]() {
      std::atomic_bool run = true;
      std::thread truncate = std::thread([&]() {
        while (run) {
          ASSERT_EQ(vn->Truncate(0), ZX_OK);
        }
      });
      for (int i = 0; i < kNTry; ++i) {
        size_t out_actual;
        ASSERT_EQ(vn.Write(buf, sizeof(buf), 0, &out_actual), ZX_OK);
      }
      run = false;
      truncate.join();
    });
    writer.join();
    vn.Close();
  }
}

TEST_P(MultiThreadsWithLFS, Write) {
  zx::result test_file1 = root()->Create("test1", fs::CreationType::kFile);
  ASSERT_TRUE(test_file1.is_ok()) << test_file1.status_string();
  zx::result test_file2 = root()->Create("test2", fs::CreationType::kFile);
  ASSERT_TRUE(test_file2.is_ok()) << test_file2.status_string();
  TestFile vn1(fbl::RefPtr<File>::Downcast(*std::move(test_file1)));
  TestFile vn2(fbl::RefPtr<File>::Downcast(*std::move(test_file2)));

  constexpr uint32_t kNumFiles = 2;
  uint32_t file_size =
      (fs().GetSuperblockInfo().GetTotalBlockCount() - kNrCursegType * kDefaultBlocksPerSegment) /
      kNumFiles;
  uint8_t buf[kBlockSize] = {1};
  // 2 iterations are enough to touch every block and trigger gc.
  for (int i = 0; i < 2; ++i) {
    std::thread writer1 = std::thread([&]() {
      for (uint32_t i = 0; i < file_size; ++i) {
        size_t out_actual;
        ASSERT_EQ(vn1.Write(buf, sizeof(buf), i * kBlockSize, &out_actual), ZX_OK);
        ASSERT_EQ(out_actual, sizeof(buf));
      }
    });

    std::thread writer2 = std::thread([&]() {
      for (uint32_t i = 0; i < file_size; ++i) {
        size_t out_actual;
        ASSERT_EQ(vn2.Write(buf, sizeof(buf), i * kBlockSize, &out_actual), ZX_OK);
        ASSERT_EQ(out_actual, sizeof(buf));
      }
    });

    writer1.join();
    writer2.join();
  }
  vn1.Close();
  vn2.Close();
}

const std::array<bool, 2> kAllocParams = {false, true};
INSTANTIATE_TEST_SUITE_P(/*no prefix*/, MultiThreadsWithLFS, ::testing::ValuesIn(kAllocParams));

TEST_F(MultiThreads, Create) {
  zx::result child = root()->Create("dir", fs::CreationType::kDirectory);
  ASSERT_TRUE(child.is_ok()) << child.status_string();
  {
    TestDir child_dir(fbl::RefPtr<Dir>::Downcast(*std::move(child)));
    constexpr int kNThreads = 10;
    constexpr int kNEntries = 100;
    std::thread threads[kNThreads];
    for (auto nThread = 0; nThread < kNThreads; ++nThread) {
      threads[nThread] = std::thread([nThread, &child_dir]() {
        // Create dentries more than MaxInlineDentry() to trigger ConvertInlineDir().
        for (uint32_t child_count = 0; child_count < kNEntries; ++child_count) {
          umode_t mode = child_count % 2 == 0 ? S_IFDIR : S_IFREG;
          auto child_name = child_count + nThread * kNEntries;
          child_dir.CreateChild(mode, std::to_string(child_name));
        }
      });
    }

    for (auto& thread : threads) {
      thread.join();
    }

    // Verify dentries.
    for (uint32_t child = 0; child < kNThreads * kNEntries; ++child) {
      fbl::RefPtr<fs::Vnode> child_vn;
      ASSERT_EQ(child_dir->Lookup(std::to_string(child), &child_vn), ZX_OK);
      ASSERT_EQ(fbl::RefPtr<VnodeF2fs>::Downcast(child_vn)->IsDir(), (child % 2) == 0);
    }

    // It should not have inline entires.
    child_dir.CheckNotInline();
    child_dir.Close();
  }
}

TEST_F(MultiThreads, Unlink) {
  std::string dir_name("dir");
  zx::result child = root()->Create(dir_name, fs::CreationType::kDirectory);
  ASSERT_TRUE(child.is_ok()) << child.status_string();
  {
    TestDir child_dir(fbl::RefPtr<Dir>::Downcast(*std::move(child)));

    constexpr int kNThreads = 10;
    constexpr int kNEntries = 100;
    std::thread threads[kNThreads];

    // create child vnodes.
    for (uint32_t child = 0; child < kNThreads * kNEntries; ++child) {
      umode_t mode = child % 2 == 0 ? S_IFDIR : S_IFREG;
      child_dir.CreateChild(mode, std::to_string(child));
    }

    for (auto nThread = 0; nThread < kNThreads; ++nThread) {
      threads[nThread] = std::thread([nThread, &child_dir]() {
        // Each thread deletes dentries to make |child_dir| empty.
        for (uint32_t child_count = 0; child_count < kNEntries; ++child_count) {
          auto child_name = child_count + nThread * kNEntries;
          bool is_dir = child_name % 2 == 0;
          if (is_dir) {
            child_dir.DeleteDir(std::to_string(child_name));
          } else {
            child_dir.DeleteFile(std::to_string(child_name));
          }
        }
      });
    }

    for (auto& thread : threads) {
      thread.join();
    }

    // If |child_dir| is empty, it should be successful.
    root().DeleteDir(dir_name);
    child_dir.Close();
  }
}

}  // namespace
}  // namespace f2fs
