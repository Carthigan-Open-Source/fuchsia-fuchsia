// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/storage/f2fs/test/unit/test_env.h"

namespace f2fs {
namespace {

// It opens |name| in |parent|. It returns nullptr unless |name| exists as a directory when
// |is_dir| is true, or as a file when |is_dir| is false.
fbl::RefPtr<VnodeF2fs> OpenChild(Dir &parent, std::string_view name, bool is_dir) {
  fbl::RefPtr<fs::Vnode> vnode;
  if (zx_status_t status = parent.Lookup(name, &vnode); status != ZX_OK) {
    ADD_FAILURE() << "Lookup(" << name << ") returns " << zx_status_get_string(status);
    return nullptr;
  }
  fbl::RefPtr<VnodeF2fs> child = fbl::RefPtr<VnodeF2fs>::Downcast(std::move(vnode));
  if (is_dir ? !child->IsDir() : !child->IsReg()) {
    ADD_FAILURE() << name << " is not a " << (is_dir ? "directory" : "file");
    return nullptr;
  }
  if (zx_status_t status = child->Open(nullptr); status != ZX_OK) {
    ADD_FAILURE() << "Open(" << name << ") returns " << zx_status_get_string(status);
    return nullptr;
  }
  return child;
}

}  // namespace

F2fsTestEnv::F2fsTestEnv(TestEnvOptions options) : options_(std::move(options)) {
  Format();
  if (options_.mount) {
    Mount();
  }
}

F2fsTestEnv::~F2fsTestEnv() {
  if (is_mounted()) {
    Unmount();
  }
  if (options_.fsck_on_exit && bc_) {
    EXPECT_EQ(Fsck(), ZX_OK);
  }
}

F2fs &F2fsTestEnv::fs() {
  ZX_ASSERT(fs_);
  return *fs_;
}

const TestDir &F2fsTestEnv::root() {
  ZX_ASSERT(root_);
  return root_;
}

BcacheMapper &F2fsTestEnv::device() {
  ZX_ASSERT(!is_mounted() && bc_);
  return *bc_;
}

void F2fsTestEnv::Format() {
  FileTester::MkfsOnFakeDevWithOptions(&bc_, options_.mkfs_options, options_.block_count,
                                       options_.block_size, options_.supports_trim);
}

void F2fsTestEnv::Mount() {
  ASSERT_FALSE(is_mounted());
  ASSERT_TRUE(bc_);
  FileTester::MountWithOptions(loop_.dispatcher(), options_.mount_options, &bc_, &fs_);
  ASSERT_TRUE(fs_);
  fbl::RefPtr<VnodeF2fs> root;
  FileTester::CreateRoot(fs_.get(), &root);
  ASSERT_TRUE(root);
  root_ = TestDir(fbl::RefPtr<Dir>::Downcast(std::move(root)));
}

void F2fsTestEnv::Unmount() {
  ASSERT_TRUE(is_mounted());
  root_.Close();
  FileTester::Unmount(std::move(fs_), &bc_);
}

void F2fsTestEnv::Remount() {
  Unmount();
  Mount();
}

void F2fsTestEnv::PowerCut() {
  ASSERT_TRUE(is_mounted());
  root_.Close();
  FileTester::SuddenPowerOff(std::move(fs_), &bc_);
}

zx_status_t F2fsTestEnv::Fsck(const FsckOptions &options) {
  ZX_ASSERT(!is_mounted() && bc_);
  return f2fs::Fsck(std::move(bc_), options, &bc_);
}

std::unique_ptr<BcacheMapper> F2fsTestEnv::TakeDevice() {
  ZX_ASSERT(!is_mounted() && bc_);
  return std::move(bc_);
}

void F2fsTestEnv::PutDevice(std::unique_ptr<BcacheMapper> device) {
  ZX_ASSERT(!is_mounted() && !bc_);
  bc_ = std::move(device);
}

TestFile TestDir::CreateFile(std::string_view name) const {
  ZX_ASSERT(get());
  zx::result vnode = get()->Create(name, fs::CreationType::kFile);
  EXPECT_TRUE(vnode.is_ok()) << vnode.status_string();
  if (vnode.is_error()) {
    return {};
  }
  return TestFile(fbl::RefPtr<File>::Downcast(*std::move(vnode)));
}

TestDir TestDir::CreateDir(std::string_view name) const {
  ZX_ASSERT(get());
  zx::result vnode = get()->Create(name, fs::CreationType::kDirectory);
  EXPECT_TRUE(vnode.is_ok()) << vnode.status_string();
  if (vnode.is_error()) {
    return {};
  }
  return TestDir(fbl::RefPtr<Dir>::Downcast(*std::move(vnode)));
}

TestFile TestDir::OpenFile(std::string_view name) const {
  ZX_ASSERT(get());
  return TestFile(fbl::RefPtr<File>::Downcast(OpenChild(*get(), name, false)));
}

TestDir TestDir::OpenDir(std::string_view name) const {
  ZX_ASSERT(get());
  return TestDir(fbl::RefPtr<Dir>::Downcast(OpenChild(*get(), name, true)));
}

}  // namespace f2fs
