// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_BLOCK_BIN_LSBLK_LSBLK_H_
#define SRC_DEVICES_BLOCK_BIN_LSBLK_LSBLK_H_

#include <fidl/fuchsia.hardware.skipblock/cpp/wire.h>
#include <fidl/fuchsia.storage.block/cpp/wire.h>

#include <string>

namespace lsblk {

// Queries |device| and formats its row of the block device table. |id| is the name of the device's
// directory entry and |source| describes where the device comes from. A column stays empty when
// |device| does not report the value for it.
std::string FormatBlockDevice(const char* id,
                              fidl::UnownedClientEnd<fuchsia_storage_block::Block> device,
                              const std::string& source);

// Queries |device| and formats its row of the block device table. |id| is the name of the device's
// directory entry and |topological_path| is the topological path of the device. The size and type
// columns stay empty when |device| does not report its partition information.
std::string FormatSkipBlockDevice(
    const char* id, fidl::UnownedClientEnd<fuchsia_hardware_skipblock::SkipBlock> device,
    const std::string& topological_path);

}  // namespace lsblk

#endif  // SRC_DEVICES_BLOCK_BIN_LSBLK_LSBLK_H_
