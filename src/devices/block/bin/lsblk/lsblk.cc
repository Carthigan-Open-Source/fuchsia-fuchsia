// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/block/bin/lsblk/lsblk.h"

#include <inttypes.h>
#include <stdio.h>
#include <string.h>
#include <zircon/types.h>

#include <gpt/guid.h>

#include "src/lib/fxl/strings/string_printf.h"

namespace fuchsia_block = fuchsia_storage_block;

namespace lsblk {
namespace {

char* size_to_cstring(char* str, size_t maxlen, uint64_t size) {
  constexpr size_t kibi = 1024;
  const char* unit;
  uint64_t div;
  if (size < kibi) {
    unit = "";
    div = 1;
  } else if (size >= kibi && size < kibi * kibi) {
    unit = "K";
    div = kibi;
  } else if (size >= kibi * kibi && size < kibi * kibi * kibi) {
    unit = "M";
    div = kibi * kibi;
  } else if (size >= kibi * kibi * kibi && size < kibi * kibi * kibi * kibi) {
    unit = "G";
    div = kibi * kibi * kibi;
  } else {
    unit = "T";
    div = kibi * kibi * kibi * kibi;
  }
  snprintf(str, maxlen, "%" PRIu64 "%s", size / div, unit);
  return str;
}

}  // namespace

std::string FormatBlockDevice(const char* id,
                              fidl::UnownedClientEnd<fuchsia_storage_block::Block> device,
                              const std::string& source) {
  char sizestr[10] = {};
  fuchsia_block::wire::BlockInfo block_info;
  {
    if (const fidl::WireResult result = fidl::WireCall(device)->GetInfo(); result.ok()) {
      if (const fit::result response = result.value(); response.is_ok()) {
        block_info = response.value()->info;
        size_to_cstring(sizestr, sizeof(sizestr), block_info.block_size * block_info.block_count);
      }
    }
  }

  std::string type;
  std::string label;
  {
    if (const fidl::WireResult result = fidl::WireCall(device)->GetTypeGuid(); result.ok()) {
      if (const fidl::WireResponse response = result.value();
          response.status == ZX_OK && response.guid != nullptr) {
        type = gpt::KnownGuid::TypeDescription(response.guid->value.data());
      }
    }
    if (const fidl::WireResult result = fidl::WireCall(device)->GetName(); result.ok()) {
      if (const fidl::WireResponse response = result.value(); response.status == ZX_OK) {
        label = response.name.get();
      }
    }
  }

  char flags[20] = {};
  if (block_info.flags & fuchsia_block::wire::DeviceFlag::kReadonly) {
    strlcat(flags, "RO ", sizeof(flags));
  }
  if (block_info.flags & fuchsia_block::wire::DeviceFlag::kRemovable) {
    strlcat(flags, "RE ", sizeof(flags));
  }
  return fxl::StringPrintf("%-3s %4s %-16s %-20s %-6s %s\n", id, sizestr, type.c_str(),
                           label.c_str(), flags, source.c_str());
}

std::string FormatSkipBlockDevice(
    const char* id, fidl::UnownedClientEnd<fuchsia_hardware_skipblock::SkipBlock> device,
    const std::string& topological_path) {
  char sizestr[10] = {};
  std::string type;
  if (const fidl::WireResult result = fidl::WireCall(device)->GetPartitionInfo(); result.ok()) {
    if (const fidl::WireResponse response = result.value(); response.status == ZX_OK) {
      size_to_cstring(
          sizestr, sizeof(sizestr),
          response.partition_info.block_size_bytes * response.partition_info.partition_block_count);
      type = gpt::KnownGuid::TypeDescription(response.partition_info.partition_guid.data());
    }
  }
  return fxl::StringPrintf("%-3s %4s %-16s %-20s %-6s %s\n", id, sizestr, type.c_str(), "", "",
                           topological_path.c_str());
}

}  // namespace lsblk
