// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/storage/lib/fs_management/cpp/mkfs_with_default.h"

#include <fidl/fuchsia.fxfs/cpp/wire.h>

#include <iostream>

#include "src/storage/lib/fs_management/cpp/admin.h"
#include "src/storage/lib/fs_management/cpp/mount.h"

namespace fs_management {

zx::result<> MkfsWithDefault(
    const std::function<zx::result<fidl::ClientEnd<fuchsia_storage_block::Block>>()>& connect_block,
    FsComponent& component, const MkfsOptions& options,
    fidl::ClientEnd<fuchsia_fxfs::Crypt> crypt_client) {
  zx::result mkfs_device = connect_block();
  if (mkfs_device.is_error()) {
    return mkfs_device.take_error();
  }
  auto status = zx::make_result(Mkfs(std::move(*mkfs_device), component, options));
  if (status.is_error())
    return status.take_error();
  zx::result device = connect_block();
  if (device.is_error()) {
    return device.take_error();
  }
  auto fs = MountMultiVolume(std::move(device.value()), component, {});
  if (fs.is_error()) {
    std::cerr << "Could not mount to create default volume: " << fs.status_string() << std::endl;
    return fs.take_error();
  }
  fidl::Arena arena;
  auto mount_options =
      fuchsia_fs_startup::wire::MountOptions::Builder(arena).crypt(std::move(crypt_client)).Build();
  auto volume =
      fs->CreateVolume("default", fuchsia_fs_startup::wire::CreateOptions(), mount_options);
  if (volume.is_error()) {
    std::cerr << "Failed to create default volume: " << volume.status_string() << std::endl;
    return volume.take_error();
  }
  return zx::ok();
}

}  // namespace fs_management
