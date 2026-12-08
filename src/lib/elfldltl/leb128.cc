// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/elfldltl/dwarf/encoding.h>

#include <bit>

namespace elfldltl::dwarf {

std::optional<Uleb128> Uleb128::Read(std::span<const std::byte> bytes) {
  Uleb128 result;
  unsigned int shift = 0;
  while (!bytes.empty() && shift < 64) [[likely]] {
    ++result.size_bytes;
    const uint8_t byte = static_cast<uint8_t>(bytes.front());
    if (shift == 63 && byte > 1) [[unlikely]] {
      return std::nullopt;
    }
    result.value |= static_cast<uint64_t>(byte & 0x7f) << shift;
    if ((byte & 0x80) == 0) {
      return result;
    }
    bytes = bytes.subspan(1);
    shift += 7;
  }
  return std::nullopt;
}

std::optional<Sleb128> Sleb128::Read(std::span<const std::byte> bytes) {
  Sleb128 result;
  unsigned int shift = 0;
  while (!bytes.empty() && shift < 64) [[likely]] {
    ++result.size_bytes;
    const uint8_t byte = static_cast<uint8_t>(bytes.front());
    if (shift == 63 && byte != 0x00 && byte != 0x7f) [[unlikely]] {
      return std::nullopt;
    }
    result.value |= std::bit_cast<int64_t>(static_cast<uint64_t>(byte & 0x7f) << shift);
    if ((byte & 0x80) == 0) {
      if (shift + 7 < 64) {
        const uint64_t sign_bit = uint64_t{1} << (shift + 6);
        uint64_t value = std::bit_cast<uint64_t>(result.value);
        if ((value & sign_bit) != 0) {
          value |= ~(sign_bit - 1);
        }
        result.value = std::bit_cast<int64_t>(value);
      }
      return result;
    }
    bytes = bytes.subspan(1);
    shift += 7;
  }
  return std::nullopt;
}

}  // namespace elfldltl::dwarf
