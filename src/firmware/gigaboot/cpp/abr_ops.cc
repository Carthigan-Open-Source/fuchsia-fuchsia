// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "abr_ops.h"

#include <zircon/hw/gpt.h>

#include <string_view>

#include "gpt.h"
#include "utils.h"

namespace gigaboot {
namespace {

bool ReadAbrMetaData(void* context, size_t size, uint8_t* buffer) {
  if (size > 0 && buffer == nullptr) {
    return false;
  }

  auto gpt_device = FindEfiGptDevice();
  if (gpt_device.is_error()) {
    return false;
  }

  if (gpt_device->Load().is_error()) {
    return false;
  }

  std::string_view part = MaybeMapPartitionName(*gpt_device, GPT_DURABLE_BOOT_NAME);
  return gpt_device->ReadPartition(part, 0, size, buffer).is_ok();
}

bool WriteAbrMetaData(void* context, const uint8_t* buffer, size_t size) {
  if (size > 0 && buffer == nullptr) {
    return false;
  }

  auto gpt_device = FindEfiGptDevice();
  if (gpt_device.is_error()) {
    return false;
  }

  if (gpt_device->Load().is_error()) {
    return false;
  }

  std::string_view part = MaybeMapPartitionName(*gpt_device, GPT_DURABLE_BOOT_NAME);
  return gpt_device->WritePartition(part, buffer, 0, size).is_ok();
}

}  // namespace

AbrOps GetAbrOps() {
  return AbrOps{
      .context = nullptr,
      .read_abr_metadata = ReadAbrMetaData,
      .write_abr_metadata = WriteAbrMetaData,
      .read_abr_metadata_custom = nullptr,
      .write_abr_metadata_custom = nullptr,
  };
}

}  // namespace gigaboot
