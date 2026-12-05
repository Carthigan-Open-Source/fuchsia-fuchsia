// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_STORAGE_TESTING_FVM_H_
#define SRC_STORAGE_TESTING_FVM_H_

#include <fidl/fuchsia.storage.block/cpp/wire.h>
#include <lib/zx/result.h>

#include <array>
#include <optional>
#include <string>
#include <string_view>

#include "src/storage/lib/fs_management/cpp/mount.h"

namespace storage {

constexpr const char* kTestPartitionName = "fs-test-partition";

struct FvmOptions {
  std::string_view name = kTestPartitionName;

  // If not set, a test GUID type is used.
  std::optional<std::array<uint8_t, 16>> type;

  uint64_t initial_fvm_slice_count = 1;
};

// Manages an FVM component instance.
class FvmInstance {
 public:
  FvmInstance(fs_management::FsComponent component, fs_management::StartedMultiVolumeFilesystem fs)
      : component_(std::move(component)), fs_(std::move(fs)) {}

  fs_management::StartedMultiVolumeFilesystem& fs() { return fs_; }
  const fs_management::StartedMultiVolumeFilesystem& fs() const { return fs_; }

 protected:
  fs_management::FsComponent component_;
  fs_management::StartedMultiVolumeFilesystem fs_;
};

// Manages a specific partition and a launched FVM component.
class FvmPartition {
 public:
  FvmPartition(FvmInstance fvm, std::string_view partition_name)
      : fvm_(std::move(fvm)), partition_name_(partition_name) {}

  zx::result<fidl::ClientEnd<fuchsia_storage_block::Block>> Connect() const;

  FvmInstance& fvm() { return fvm_; }
  const std::string& partition_name() const { return partition_name_; }

  // Sets the limit for the partition (in bytes).  See fuchsia.fs.startup.Volume::SetLimit.
  zx::result<> SetLimit(uint64_t limit);

 private:
  FvmInstance fvm_;
  std::string partition_name_;
};

// Formats the given block device to be FVM managed, launches an FVM component, and creates a new
// partition on the device.
zx::result<FvmPartition> CreateFvmPartition(fidl::ClientEnd<fuchsia_storage_block::Block> device,
                                            size_t slice_size, const FvmOptions& options = {});

// Launches an FVM component for the given device, and opens the partition which was previously
// created by `CreateFvmPartition`.
zx::result<FvmPartition> OpenFvmPartition(fidl::ClientEnd<fuchsia_storage_block::Block> device,
                                          std::string_view partition_name = kTestPartitionName);

}  // namespace storage

#endif  // SRC_STORAGE_TESTING_FVM_H_
