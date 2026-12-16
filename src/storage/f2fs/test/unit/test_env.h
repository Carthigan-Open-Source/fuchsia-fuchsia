// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_STORAGE_F2FS_TEST_UNIT_TEST_ENV_H_
#define SRC_STORAGE_F2FS_TEST_UNIT_TEST_ENV_H_

#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>

#include <functional>
#include <memory>
#include <string>
#include <string_view>
#include <unordered_set>
#include <utility>

#include <gtest/gtest.h>

#include "src/storage/f2fs/f2fs.h"
#include "src/storage/f2fs/fsck.h"
#include "src/storage/f2fs/test/unit/unit_lib.h"

namespace f2fs {

// An open vnode. It closes the vnode when it goes out of scope.
template <typename T>
class OpenVnode {
 public:
  OpenVnode() = default;
  explicit OpenVnode(fbl::RefPtr<T> vnode) : vnode_(std::move(vnode)) {}
  OpenVnode(const OpenVnode &) = delete;
  OpenVnode &operator=(const OpenVnode &) = delete;
  OpenVnode(OpenVnode &&other) noexcept : vnode_(std::move(other.vnode_)) {}
  OpenVnode &operator=(OpenVnode &&other) noexcept {
    if (this != &other) {
      Close();
      vnode_ = std::move(other.vnode_);
    }
    return *this;
  }
  ~OpenVnode() { Close(); }

  void Close() {
    if (vnode_) {
      EXPECT_EQ(vnode_->Close(), ZX_OK);
      vnode_.reset();
    }
  }

  explicit operator bool() const { return static_cast<bool>(vnode_); }
  T *get() const { return vnode_.get(); }
  T *operator->() const { return vnode_.get(); }
  T &operator*() const { return *vnode_; }

 private:
  fbl::RefPtr<T> vnode_;
};

// An open file.
class TestFile : public OpenVnode<File> {
 public:
  using OpenVnode<File>::OpenVnode;

  // They write or read through a stream of the file, and return the status.
  zx_status_t Write(const void *data, size_t len, size_t offset, size_t *out_actual);
  zx_status_t Read(void *data, size_t len, size_t offset, size_t *out_actual);
  // It writes |data| at the end of the file, and expects that the whole |data| is written.
  void Append(const void *data, size_t len);
  // It reads |len| bytes from |offset|, and expects that all of them are read.
  void ReadAt(void *data, size_t len, size_t offset);
  // It writes |data| at the end of the inline data of the file. It does nothing unless the file
  // keeps inline data and has room for |data|.
  void AppendInline(const void *data, size_t len);
};

// An open directory.
class TestDir : public OpenVnode<Dir> {
 public:
  using OpenVnode<Dir>::OpenVnode;

  // They create |name| in the directory.
  TestFile CreateFile(std::string_view name) const;
  TestDir CreateDir(std::string_view name) const;
  // They open |name| in the directory. It should exist as a file for OpenFile(), and as a
  // directory for OpenDir().
  TestFile OpenFile(std::string_view name) const;
  TestDir OpenDir(std::string_view name) const;

  // It creates |name| whose type is |mode|, S_IFREG or S_IFDIR, and closes it.
  void CreateChild(umode_t mode, std::string_view name) const;
  // They delete |name|. DeleteDir() expects that |name| is a directory.
  void DeleteFile(std::string_view name) const;
  void DeleteDir(std::string_view name) const;

  // It expects that Readdir() gives |children| and ".".
  void CheckChildren(std::unordered_set<std::string> children) const;
  // It expects that the dentry block |bidx| has |children|.
  void CheckChildrenInBlock(uint64_t bidx, std::unordered_set<std::string> children) const;
  // They expect that the directory keeps its entries in its inode, or in dentry blocks.
  void CheckInline() const;
  void CheckNotInline() const;
};

struct TestEnvOptions {
  // It sets |option| of |mount_options| to |value|.
  TestEnvOptions &SetMountOption(MountOption option, size_t value) {
    EXPECT_EQ(mount_options.SetValue(option, value), ZX_OK);
    return *this;
  }

  uint64_t block_count = kDefaultSectorCount;
  uint32_t block_size = kDefaultSectorSize;
  bool supports_trim = true;
  MkfsOptions mkfs_options;
  MountOptions mount_options;
  // It mounts f2fs when F2fsTestEnv is created.
  bool mount = true;
  // It runs fsck on the device when F2fsTestEnv goes out of scope.
  bool fsck_on_exit = true;
};

// A f2fs instance on a fake block device. It formats the device and mounts f2fs when it is
// created. It unmounts f2fs and runs fsck when it goes out of scope with the device.
class F2fsTestEnv {
 public:
  using DeviceHook =
      std::function<zx_status_t(const BlockFifoRequest &request, const zx::vmo *vmo)>;

  // It makes a fake device with |options|.
  static zx::result<std::unique_ptr<BcacheMapper>> CreateDevice(const TestEnvOptions &options = {});
  // It makes a fake device with |options|, and formats it.
  static zx::result<std::unique_ptr<BcacheMapper>> FormatDevice(const TestEnvOptions &options = {});

  explicit F2fsTestEnv(TestEnvOptions options = {});
  // It uses |device|, which should have f2fs, instead of formatting a new device.
  explicit F2fsTestEnv(std::unique_ptr<BcacheMapper> device, TestEnvOptions options = {});
  F2fsTestEnv(const F2fsTestEnv &) = delete;
  F2fsTestEnv &operator=(const F2fsTestEnv &) = delete;
  ~F2fsTestEnv();

  // They are available while f2fs is mounted.
  F2fs &fs();
  const TestDir &root();

  void Mount();
  // It writes a checkpoint, and unmounts f2fs.
  void Unmount();
  // It unmounts f2fs, and mounts it again.
  void Remount();
  // It unmounts f2fs as if the device lost power. The device keeps only what f2fs wrote.
  void PowerCut();
  // It runs fsck on the device that f2fs does not mount.
  zx_status_t Fsck(const FsckOptions &options = {});

  // The block device, which is available while f2fs does not mount it.
  BcacheMapper &device();
  // It gives the block device away. PutDevice() gets it back.
  std::unique_ptr<BcacheMapper> TakeDevice();
  void PutDevice(std::unique_ptr<BcacheMapper> device);

  // It makes an open file that no directory has. The file does not have its inode block yet.
  TestFile CreateFileWithoutParent();

  // It sets |hook| on the fake block devices of |device|. They call |hook| for every request, and
  // fail the request with the status that |hook| returns. nullptr removes the hook.
  static void SetDeviceHook(BcacheMapper &device, DeviceHook hook);
  // It sets |hook| on the device of F2fsTestEnv.
  void SetDeviceHook(DeviceHook hook);

  // It skips fsck when F2fsTestEnv goes out of scope.
  void DisableFsck() { options_.fsck_on_exit = false; }

  // The loop that the vfs of f2fs runs on.
  async::Loop &loop() { return loop_; }

  bool is_mounted() const { return static_cast<bool>(fs_); }
  MountOptions &mount_options() { return options_.mount_options; }

 private:
  void Format();
  // It takes the device back from |fs_|, and destroys |fs_|.
  void ReleaseDevice();

  TestEnvOptions options_;
  async::Loop loop_{&kAsyncLoopConfigAttachToCurrentThread};
  std::unique_ptr<BcacheMapper> bc_;
  std::unique_ptr<F2fs> fs_;
  TestDir root_;
};

// A fixture for the tests that follow the sequence of F2fsTestEnv. A test starts with f2fs
// mounted on a new filesystem, and f2fs is unmounted and checked by fsck after the test.
class F2fsTest : public testing::Test {
 protected:
  explicit F2fsTest(TestEnvOptions options = {}) : env_(std::move(options)) {}

  F2fs &fs() { return env_.fs(); }
  const TestDir &root() { return env_.root(); }

  F2fsTestEnv env_;
};

// A fixture for the tests that work on a file in the root directory.
class F2fsFileTest : public F2fsTest {
 protected:
  static constexpr std::string_view kFileName = "file";

  explicit F2fsFileTest(TestEnvOptions options = {}) : F2fsTest(std::move(options)) {}

  // It creates the file here, so that the test stops when the file is not created.
  void SetUp() override {
    file_ = root().CreateFile(kFileName);
    ASSERT_TRUE(file_);
  }

  File &file() {
    ZX_ASSERT(file_);
    return *file_;
  }

  LockedPage GetLockedPage(pgoff_t index) {
    LockedPage page;
    ZX_ASSERT(file().GrabLockedPage(index, &page) == ZX_OK);
    return page;
  }

  fbl::RefPtr<Page> GetPage(pgoff_t index) {
    zx::result pages = file().GrabPages(index, index + 1);
    ZX_ASSERT(pages.is_ok());
    return pages->front();
  }

  TestFile file_;
};

}  // namespace f2fs

#endif  // SRC_STORAGE_F2FS_TEST_UNIT_TEST_ENV_H_
