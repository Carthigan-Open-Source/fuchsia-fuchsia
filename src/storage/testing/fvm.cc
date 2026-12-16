// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/storage/testing/fvm.h"

#include <fidl/fuchsia.storage.block/cpp/wire.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/syslog/cpp/macros.h>

#include "src/storage/lib/fs_management/cpp/format.h"
#include "src/storage/lib/fs_management/cpp/fvm.h"

namespace storage {
namespace {

// If `slice_size` is set, formats the device.
zx::result<FvmInstance> CreateFvmInstance(fidl::ClientEnd<fuchsia_storage_block::Block> device,
                                          std::optional<size_t> slice_size) {
  if (slice_size) {
    if (zx::result status = zx::make_result(fs_management::FvmInit(device, *slice_size));
        status.is_error()) {
      FX_LOGS(ERROR) << "Could not format disk with FVM";
      return status.take_error();
    }
  }

  // Start the FVM filesystem.
  auto component = fs_management::FsComponent::FromDiskFormat(fs_management::kDiskFormatFvm);

  auto fs = MountMultiVolume(std::move(device), component, fs_management::MountOptions());
  if (fs.is_error())
    return fs.take_error();
  return zx::ok(FvmInstance(std::move(component), *std::move(fs)));
}

constexpr std::array<uint8_t, 16> kTestPartGUID = {0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
                                                   0xFF, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07};
}  // namespace

zx::result<FvmPartition> OpenFvmPartition(fidl::ClientEnd<fuchsia_storage_block::Block> device,
                                          std::string_view partition_name) {
  zx::result fvm = CreateFvmInstance(std::move(device), std::nullopt);
  if (fvm.is_error()) {
    return fvm.take_error();
  }

  zx::result volume =
      fvm->fs().OpenVolume(partition_name, fuchsia_fs_startup::wire::MountOptions());
  if (volume.is_error()) {
    return volume.take_error();
  }

  return zx::ok(FvmPartition(*std::move(fvm), partition_name));
}

zx::result<FvmPartition> CreateFvmPartition(fidl::ClientEnd<fuchsia_storage_block::Block> device,
                                            size_t slice_size, const FvmOptions& options) {
  // Format the raw device to support FVM, and bind the FVM driver to it.
  zx::result fvm = CreateFvmInstance(std::move(device), slice_size);
  if (fvm.is_error()) {
    return fvm.take_error();
  }

  fidl::Array<uint8_t, 16> type_guid = fidl::Array<uint8_t, 16>{1, 2, 3, 4};
  memcpy(type_guid.data(), options.type ? options.type->data() : kTestPartGUID.data(), 16);

  fidl::Arena arena;
  zx::result volume =
      fvm->fs().CreateVolume(options.name,
                             fuchsia_fs_startup::wire::CreateOptions::Builder(arena)
                                 .type_guid(std::move(type_guid))
                                 .initial_size(options.initial_fvm_slice_count * slice_size)
                                 .Build(),
                             fuchsia_fs_startup::wire::MountOptions());
  if (volume.is_error())
    return volume.take_error();

  return zx::ok(FvmPartition(*std::move(fvm), options.name));
}

zx::result<> FvmPartition::SetLimit(uint64_t limit) {
  zx::result volume = component::ConnectAt<fuchsia_fs_startup::Volume>(
      fvm_.fs().ServiceDirectory(), (std::string("volumes/") + partition_name_).c_str());
  if (volume.is_error())
    return volume.take_error();
  fidl::WireResult result = fidl::WireCall(*volume)->SetLimit(limit);
  if (!result.ok()) {
    FX_LOGS(ERROR) << "SetLimit FIDL call failed: " << result.FormatDescription();
    return zx::error(result.status());
  }
  if (result->is_error()) {
    FX_LOGS(ERROR) << "SetLimit failed: " << zx_status_get_string(result->error_value());
    return zx::error(result->error_value());
  }
  return zx::ok();
}

zx::result<fidl::ClientEnd<fuchsia_storage_block::Block>> FvmPartition::Connect() const {
  const fs_management::MountedVolume* volume = fvm_.fs().GetVolume(partition_name_);
  if (!volume) {
    return zx::error(ZX_ERR_NOT_FOUND);
  }
  return component::ConnectAt<fuchsia_storage_block::Block>(
      volume->ExportRoot(),
      std::string("svc/") + fidl::DiscoverableProtocolName<fuchsia_storage_block::Block>);
}

}  // namespace storage
