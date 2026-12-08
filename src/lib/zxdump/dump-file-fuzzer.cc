// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <zircon/assert.h>

#include <algorithm>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <limits>
#include <memory>
#include <span>
#include <utility>
#include <vector>

#include <fuzzer/FuzzedDataProvider.h>

#include "dump-file.h"
#include "fuzzer-util.h"

namespace {

// Cap synthetic payloads so a single fuzzer input does not OOM.
constexpr size_t kMaxPayloadBytes = size_t{256} * 1024;
constexpr size_t kMaxOps = 32;

uint64_t ConsumeOffset(FuzzedDataProvider& provider, size_t hint_size) {
  switch (provider.ConsumeIntegralInRange<uint8_t>(0, 4)) {
    case 0:
      return 0;
    case 1:
      return provider.ConsumeIntegralInRange<uint64_t>(0, hint_size);
    case 2:
      return provider.ConsumeIntegralInRange<uint64_t>(0, hint_size + 4096);
    case 3:
      return std::numeric_limits<uint64_t>::max() -
             provider.ConsumeIntegralInRange<uint64_t>(0, 64);
    default:
      return provider.ConsumeIntegral<uint64_t>();
  }
}

uint64_t ConsumeSize(FuzzedDataProvider& provider, size_t hint_size) {
  switch (provider.ConsumeIntegralInRange<uint8_t>(0, 4)) {
    case 0:
      return 0;
    case 1:
      return provider.ConsumeIntegralInRange<uint64_t>(0, std::min<size_t>(hint_size + 64, 4096));
    case 2:
      // Exercises multi-chunk reads past ZSTD_DStreamOutSize() (128 KiB).
      return provider.ConsumeIntegralInRange<uint64_t>(0, kMaxPayloadBytes);
    case 3:
      return std::numeric_limits<uint64_t>::max() -
             provider.ConsumeIntegralInRange<uint64_t>(0, 64);
    default:
      return provider.ConsumeIntegral<uint64_t>();
  }
}

}  // namespace

extern "C" int LLVMFuzzerTestOneInput(const uint8_t* data, size_t size) {
  FuzzedDataProvider provider(data, size);

  const uint8_t backend = provider.ConsumeIntegralInRange<uint8_t>(0, 2);
  const uint8_t encoding = provider.ConsumeIntegralInRange<uint8_t>(0, 3);
  const uint8_t op_count = provider.ConsumeIntegralInRange<uint8_t>(1, kMaxOps);
  const size_t payload_len = provider.ConsumeIntegralInRange<size_t>(
      0, std::min(provider.remaining_bytes(), kMaxPayloadBytes));

  std::vector<uint8_t> raw_u8 = provider.ConsumeBytes<uint8_t>(payload_len);
  std::span<const std::byte> raw = std::as_bytes(std::span{raw_u8});

  std::vector<std::byte> storage;
  zxdump::internal::FileRange decompress_range = {.offset = 0, .size = 0};
  bool try_decompress = false;

  switch (encoding) {
    case 0:
      // Raw bytes (may happen to begin with zstd magic).
      storage.assign(raw.begin(), raw.end());
      decompress_range = {.offset = 0, .size = storage.size()};
      break;
    case 1:
      // Valid zstd frame.
      storage = zxdump::testing::CompressZstd(raw);
      decompress_range = {.offset = 0, .size = storage.size()};
      try_decompress = true;
      break;
    case 2: {
      // Truncated valid zstd frame.
      storage = zxdump::testing::CompressZstd(raw);
      if (!storage.empty()) {
        size_t cut = provider.ConsumeIntegralInRange<size_t>(0, storage.size());
        storage.resize(cut);
      }
      decompress_range = {.offset = 0, .size = storage.size()};
      try_decompress = true;
      break;
    }
    default: {
      // Embedded zstd frame bounded by FileRange with leading/trailing noise.
      std::vector<std::byte> zstd_frame = zxdump::testing::CompressZstd(raw);
      const size_t prefix_len = provider.ConsumeIntegralInRange<size_t>(0, 32);
      const size_t suffix_len = provider.ConsumeIntegralInRange<size_t>(0, 32);
      storage.resize(prefix_len, std::byte{0xaa});
      storage.insert(storage.end(), zstd_frame.begin(), zstd_frame.end());
      storage.resize(storage.size() + suffix_len, std::byte{0xff});
      decompress_range = {.offset = prefix_len, .size = zstd_frame.size()};
      try_decompress = true;
      break;
    }
  }

  fbl::unique_fd fd;
  bool try_mmap = true;
  if (backend == 2 && storage.size() <= zxdump::testing::kMaxFuzzerPipeBytes) {
    fd = zxdump::testing::MakeFuzzerPipe(storage);
  } else {
    try_mmap = (backend == 0);
    fd = zxdump::testing::MakeFuzzerFile(storage);
  }
  if (!fd) {
    return 0;
  }

  auto opened = zxdump::internal::DumpFile::Open(std::move(fd), try_mmap);
  if (opened.is_error()) {
    return 0;
  }
  std::unique_ptr<zxdump::internal::DumpFile> base_file = std::move(opened).value();
  std::unique_ptr<zxdump::internal::DumpFile> decompressed;
  zxdump::internal::DumpFile* active = base_file.get();

  const bool attempt_zstd = try_decompress || provider.ConsumeBool();
  if (attempt_zstd) {
    const uint64_t probe_size =
        std::min<uint64_t>(zxdump::internal::kHeaderProbeSize, decompress_range.size);
    auto probe = base_file->ReadProbe({.offset = decompress_range.offset, .size = probe_size});
    if (probe.is_ok() && zxdump::internal::DumpFile::IsCompressed(*probe)) {
      auto zstd_res = base_file->Decompress(decompress_range, *probe);
      if (zstd_res.is_ok()) {
        decompressed = std::move(zstd_res).value();
        active = decompressed.get();
      }
    }
  }

  // Track every ReadPermanent view and verify its bytes stay intact across
  // subsequent ephemeral reads, memory reads, and shrink_to_fit().
  std::vector<std::pair<zxdump::ByteView, std::vector<std::byte>>> permanent_views;
  std::vector<zxdump::Buffer<>> owned_buffers;
  const size_t hint_size = std::max(raw.size(), storage.size());

  for (uint8_t i = 0; i < op_count && provider.remaining_bytes() > 0; ++i) {
    const uint8_t op = provider.ConsumeIntegralInRange<uint8_t>(0, 4);
    zxdump::internal::FileRange range = {
        .offset = ConsumeOffset(provider, hint_size),
        .size = ConsumeSize(provider, hint_size),
    };
    // Raw fuzzed bytes can encode a zstd RLE bomb that expands to gigabytes;
    // bound reads on raw-decompressed streams so the harness stays within RSS
    // limits while still testing huge sizes on controlled compressed frames.
    if (decompressed && encoding == 0) {
      constexpr uint64_t kMaxRawDecompressBytes = uint64_t{64} * 1024;
      range.offset = std::min(range.offset, kMaxRawDecompressBytes);
      range.size = std::min(range.size, kMaxRawDecompressBytes);
    }

    switch (op) {
      case 0: {
        auto res = active->ReadProbe(range);
        if (res.is_ok()) {
          ZX_ASSERT(res->size() <= range.size);
        }
        break;
      }
      case 1: {
        auto res = active->ReadEphemeral(range);
        if (res.is_ok()) {
          ZX_ASSERT(res->size() == range.size);
        }
        break;
      }
      case 2: {
        auto res = active->ReadPermanent(range);
        if (res.is_ok()) {
          ZX_ASSERT(res->size() == range.size);
          permanent_views.emplace_back(*res, std::vector<std::byte>(res->begin(), res->end()));
        }
        break;
      }
      case 3: {
        auto res = active->ReadMemory(range);
        if (res.is_ok()) {
          ZX_ASSERT((*res)->size() >= range.size);
          owned_buffers.push_back(std::move(res).value());
        }
        break;
      }
      default:
        active->shrink_to_fit();
        break;
    }
  }

  for (const auto& [view, snapshot] : permanent_views) {
    ZX_ASSERT(view.size() == snapshot.size());
    ZX_ASSERT(view.empty() || std::memcmp(view.data(), snapshot.data(), snapshot.size()) == 0);
  }

  return 0;
}
