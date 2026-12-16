// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/registers/registers-io.h>
#include <zircon/assert.h>
#include <zircon/compiler.h>

#include <type_traits>

namespace registers {

namespace {

std::pair<uint64_t, uint8_t> ExtractMaskAndWidth(
    const fuchsia_hardware_registers::wire::Mask& mask) {
  switch (mask.Which()) {
    case fuchsia_hardware_registers::wire::Mask::Tag::kR8:
      return std::make_pair(static_cast<uint64_t>(mask.r8()), uint8_t{1});
    case fuchsia_hardware_registers::wire::Mask::Tag::kR16:
      return std::make_pair(static_cast<uint64_t>(mask.r16()), uint8_t{2});
    case fuchsia_hardware_registers::wire::Mask::Tag::kR32:
      return std::make_pair(static_cast<uint64_t>(mask.r32()), uint8_t{4});
    case fuchsia_hardware_registers::wire::Mask::Tag::kR64:
      return std::make_pair(mask.r64(), uint8_t{8});
    default:
      ZX_PANIC("Unexpected Mask tag");
  }
}

template <typename WireResult>
zx::result<> UnwrapStatus(const WireResult& res) {
  if (!res.ok()) {
    return zx::error(res.status());
  }
  if (res->is_error()) {
    return zx::error(res->error_value());
  }
  return zx::ok();
}

template <typename IntType>
zx::result<IntType> CallReadRegister(
    const fidl::WireSyncClient<fuchsia_hardware_registers::Device>& client, uint64_t offset,
    IntType mask) {
  auto unwrap = [](const auto& res) -> zx::result<IntType> {
    if (zx::result status = UnwrapStatus(res); status.is_error()) {
      return status.take_error();
    }
    return zx::ok(res->value()->value);
  };
  if constexpr (std::is_same_v<IntType, uint8_t>) {
    return unwrap(client->ReadRegister8(offset, mask));
  } else if constexpr (std::is_same_v<IntType, uint16_t>) {
    return unwrap(client->ReadRegister16(offset, mask));
  } else if constexpr (std::is_same_v<IntType, uint32_t>) {
    return unwrap(client->ReadRegister32(offset, mask));
  } else {
    static_assert(std::is_same_v<IntType, uint64_t>, "Unsupported register integer type");
    return unwrap(client->ReadRegister64(offset, mask));
  }
}

template <typename IntType>
zx::result<> CallWriteRegister(
    const fidl::WireSyncClient<fuchsia_hardware_registers::Device>& client, uint64_t offset,
    IntType mask, IntType value) {
  if constexpr (std::is_same_v<IntType, uint8_t>) {
    return UnwrapStatus(client->WriteRegister8(offset, mask, value));
  } else if constexpr (std::is_same_v<IntType, uint16_t>) {
    return UnwrapStatus(client->WriteRegister16(offset, mask, value));
  } else if constexpr (std::is_same_v<IntType, uint32_t>) {
    return UnwrapStatus(client->WriteRegister32(offset, mask, value));
  } else {
    static_assert(std::is_same_v<IntType, uint64_t>, "Unsupported register integer type");
    return UnwrapStatus(client->WriteRegister64(offset, mask, value));
  }
}

}  // namespace

zx::result<Registers> Registers::Create(
    fidl::ClientEnd<fuchsia_hardware_registers::Device> client_end) {
  if (!client_end.is_valid()) {
    return zx::error(ZX_ERR_BAD_HANDLE);
  }
  fidl::WireSyncClient<fuchsia_hardware_registers::Device> client(std::move(client_end));

  fidl::WireResult result = client->GetMasks();
  if (zx::result status = UnwrapStatus(result); status.is_error()) {
    return status.take_error();
  }

  std::vector<GrantRange> grants;
  grants.reserve(result->value()->masks.size());
  for (const auto& entry : result->value()->masks) {
    if (!entry.has_offset() || !entry.has_mask() || !entry.has_count() || entry.count() == 0) {
      return zx::error(ZX_ERR_INVALID_ARGS);
    }
    const auto [mask_bits, width] = ExtractMaskAndWidth(entry.mask());
    if ((entry.offset() % width) != 0) {
      return zx::error(ZX_ERR_INVALID_ARGS);
    }
    const uint64_t span_bytes = static_cast<uint64_t>(entry.count()) * width;
    uint64_t end_offset = 0;
    if (add_overflow(entry.offset(), span_bytes, &end_offset)) {
      return zx::error(ZX_ERR_INVALID_ARGS);
    }
    grants.push_back(GrantRange{
        .base = entry.offset(),
        .count = entry.count(),
        .width = width,
        .mask = mask_bits,
    });
  }

  return zx::ok(Registers(std::move(client), std::move(grants)));
}

std::optional<uint64_t> Registers::LookupGrant(uint32_t offset, uint8_t expected_width) const {
  for (const GrantRange& range : grants_) {
    const uint64_t span = range.count * range.width;
    if (offset >= range.base && offset < range.base + span && (offset % range.width) == 0) {
      if (range.width != expected_width) {
        return std::nullopt;
      }
      return range.mask;
    }
  }
  return std::nullopt;
}

template <typename IntType>
zx::result<IntType> Registers::ReadRegister(uint32_t offset) const {
  std::optional<uint64_t> grant_mask = LookupGrant(offset, sizeof(IntType));
  if (!grant_mask.has_value()) {
    return zx::error(ZX_ERR_OUT_OF_RANGE);
  }

  const IntType grant = static_cast<IntType>(*grant_mask);
  zx::result<IntType> read_res = CallReadRegister(client_, offset, grant);
  if (read_res.is_error()) {
    return read_res.take_error();
  }

  return zx::ok(static_cast<IntType>(*read_res & grant));
}

template <typename IntType>
zx::result<> Registers::WriteRegister(IntType value, uint32_t offset) const {
  std::optional<uint64_t> grant_mask = LookupGrant(offset, sizeof(IntType));
  if (!grant_mask.has_value()) {
    return zx::error(ZX_ERR_OUT_OF_RANGE);
  }

  const IntType grant = static_cast<IntType>(*grant_mask);
  if (static_cast<IntType>(value & static_cast<IntType>(~grant)) != 0) {
    return zx::error(ZX_ERR_ACCESS_DENIED);
  }

  return CallWriteRegister(client_, offset, grant, value);
}

template zx::result<uint8_t> Registers::ReadRegister<uint8_t>(uint32_t offset) const;
template zx::result<uint16_t> Registers::ReadRegister<uint16_t>(uint32_t offset) const;
template zx::result<uint32_t> Registers::ReadRegister<uint32_t>(uint32_t offset) const;
template zx::result<uint64_t> Registers::ReadRegister<uint64_t>(uint32_t offset) const;

template zx::result<> Registers::WriteRegister<uint8_t>(uint8_t value, uint32_t offset) const;
template zx::result<> Registers::WriteRegister<uint16_t>(uint16_t value, uint32_t offset) const;
template zx::result<> Registers::WriteRegister<uint32_t>(uint32_t value, uint32_t offset) const;
template zx::result<> Registers::WriteRegister<uint64_t>(uint64_t value, uint32_t offset) const;

}  // namespace registers
