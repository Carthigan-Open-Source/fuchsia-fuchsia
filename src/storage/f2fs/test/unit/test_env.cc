// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/storage/f2fs/test/unit/test_env.h"

#include "src/storage/f2fs/fsck.h"

namespace f2fs {

F2fsTestEnv::F2fsTestEnv(TestEnvOptions options) : options_(std::move(options)) {
  Format();
  Mount();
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

Dir &F2fsTestEnv::root() {
  ZX_ASSERT(root_);
  return *root_;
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
  root_ = fbl::RefPtr<Dir>::Downcast(std::move(root));
}

void F2fsTestEnv::Unmount() {
  ASSERT_TRUE(is_mounted());
  ASSERT_EQ(root_->Close(), ZX_OK);
  root_.reset();
  FileTester::Unmount(std::move(fs_), &bc_);
}

void F2fsTestEnv::PowerCut() {
  ASSERT_TRUE(is_mounted());
  ASSERT_EQ(root_->Close(), ZX_OK);
  root_.reset();
  FileTester::SuddenPowerOff(std::move(fs_), &bc_);
}

zx_status_t F2fsTestEnv::Fsck() {
  ZX_ASSERT(!is_mounted() && bc_);
  return f2fs::Fsck(std::move(bc_), FsckOptions{.repair = false}, &bc_);
}

OpenVnode<File> F2fsTestEnv::CreateFile(Dir &parent, std::string_view name) {
  zx::result vnode = parent.Create(name, fs::CreationType::kFile);
  EXPECT_TRUE(vnode.is_ok()) << vnode.status_string();
  if (vnode.is_error()) {
    return {};
  }
  return OpenVnode<File>(fbl::RefPtr<File>::Downcast(*std::move(vnode)));
}

OpenVnode<Dir> F2fsTestEnv::CreateDir(Dir &parent, std::string_view name) {
  zx::result vnode = parent.Create(name, fs::CreationType::kDirectory);
  EXPECT_TRUE(vnode.is_ok()) << vnode.status_string();
  if (vnode.is_error()) {
    return {};
  }
  return OpenVnode<Dir>(fbl::RefPtr<Dir>::Downcast(*std::move(vnode)));
}

}  // namespace f2fs
