// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/driver/logging/cpp/logger.h>

#include <cstring>
#include <span>
#include <vector>

#include "usb-cdc-ecm-lib.h"

namespace {

zx::result<std::vector<uint8_t>> FakeMacStringDescriptor(uint8_t /*string_index*/, size_t max_len) {
  const size_t expected_str_size = sizeof(usb_string_descriptor_t) + ETH_MAC_SIZE * 4;
  if (max_len < expected_str_size) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  std::vector<uint8_t> out(expected_str_size);
  usb_string_descriptor_t usb_str = {
      .b_length = static_cast<uint8_t>(expected_str_size),
      .b_descriptor_type =
          fidl::ToUnderlying(fuchsia_hardware_usb_descriptor::DescriptorType::kString),
  };
  std::memcpy(out.data(), &usb_str, sizeof(usb_string_descriptor_t));
  uint8_t* ptr = out.data() + sizeof(usb_string_descriptor_t);
  for (size_t i = 0; i < ETH_MAC_SIZE; i++) {
    std::memcpy(ptr, "F\0F\0", 4);
    ptr += 4;
  }
  return zx::ok(std::move(out));
}

// The code under test logs through the DFv2 logger, which requires a global logger instance to be
// set. The fuzzer does not run inside a driver host, so provide a default-constructed (no-op)
// logger; emitting real log records would only slow the fuzzer down.
fdf::Logger& NoOpLogger() {
  static fdf::Logger logger;
  return logger;
}

}  // namespace

extern "C" int LLVMFuzzerTestOneInput(const uint8_t* Data, size_t Size) {
  if (!fdf::Logger::HasGlobalInstance()) {
    fdf::Logger::SetGlobalInstance(&NoOpLogger());
  }

  [[maybe_unused]] auto parser = usb_cdc_ecm::UsbCdcDescriptorParser::Parse(
      std::span<const uint8_t>(Data, Size), FakeMacStringDescriptor);
  return 0;
}
