// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// This file contains unit tests specifically for the virtual memory and software
// bounds slicing logic (e.g. CopyTo, CopyFrom, cursor math, scatter-gather) of
// FidlRequest. Tests verifying hardware DMA pinning logic, VMAR mappings, and
// FidlRequestPool are located in request-fidl-test.cc.

#include <lib/zx/result.h>
#include <lib/zx/vmar.h>
#include <lib/zx/vmo.h>
#include <zircon/assert.h>
#include <zircon/syscalls/object.h>

#include <cinttypes>
#include <cstddef>
#include <cstdint>
#include <limits>
#include <map>
#include <memory>
#include <numeric>
#include <optional>
#include <vector>

#include <gtest/gtest.h>

#include "usb/request-fidl.h"

namespace {

class FidlRequestMemoryTest : public testing::Test {
 protected:
  zx::result<usb::internal::MappedVmo> MapBuffer(fuchsia_hardware_usb_request::VmoId vmo_id) const {
    auto it = mocked_vmos_.find(vmo_id);
    if (it != mocked_vmos_.end()) {
      return zx::ok(usb::internal::MappedVmo{
          .addr = reinterpret_cast<zx_vaddr_t>(it->second.data()),
          .size = it->second.size(),
      });
    }
    return zx::error(ZX_ERR_NOT_FOUND);
  }

  usb::FidlRequest::get_mapped_func_t GetMappedCallback() {
    return [this](fuchsia_hardware_usb_request::VmoId id) { return MapBuffer(id); };
  }

  void AddBuffer(usb::FidlRequest& req, size_t alloc_size, std::optional<size_t> region_size,
                 size_t region_offset) {
    uint64_t vmo_id = next_vmo_id_++;
    mocked_vmos_[vmo_id] = std::vector<uint8_t>(alloc_size, 0);
    req.add_vmo_id(vmo_id, region_size.value_or(alloc_size), region_offset);
  }

  const std::vector<uint8_t>& GetBufferData(const usb::FidlRequest& req, size_t index) const {
    ZX_ASSERT_MSG(req->data().has_value(), "Request data is empty");
    ZX_ASSERT_MSG(index < req->data()->size(), "Index out of bounds");
    const auto& d = req->data()->at(index);
    ZX_ASSERT_MSG(d.vmo_id().has_value(), "vmo_id is missing");
    auto vmo_id = d.vmo_id().value();
    auto it = mocked_vmos_.find(vmo_id);
    ZX_ASSERT_MSG(it != mocked_vmos_.end(), "VMO ID %" PRIu64 " not mapped", vmo_id);
    return it->second;
  }

  void AssertContent(const usb::FidlRequest& req, size_t index,
                     const std::vector<uint8_t>& expected) const {
    const auto& data = GetBufferData(req, index);
    EXPECT_EQ(expected, data);
  }

  std::map<uint64_t, std::vector<uint8_t>> mocked_vmos_;
  uint64_t next_vmo_id_ = 1;
};

// Verifies standard single-buffer CopyTo and CopyFrom payload transfers.
TEST_F(FidlRequestMemoryTest, StandardTransfer) {
  usb::FidlRequest req;
  AddBuffer(req, 16, 16, 0);

  std::vector<uint8_t> src = {1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16};
  auto copied = req.CopyTo(0, src.data(), 16, GetMappedCallback());

  ASSERT_EQ(copied.size(), 1u);
  ASSERT_EQ(copied[0], 16u);
  ASSERT_NO_FATAL_FAILURE(AssertContent(req, 0, src));

  std::vector<uint8_t> dst(16, 0);
  auto read = req.CopyFrom(0, dst.data(), 16, GetMappedCallback());
  ASSERT_EQ(read.size(), 1u);
  ASSERT_EQ(read[0], 16u);
  EXPECT_EQ(src, dst);
}

// Verifies that every FidlRequest copy and cache helper holds the MappedVmo::owner returned by
// get_mapped for as long as it accesses the mapping, and releases it before returning. Each lookup
// maps a real VMO afresh and its owner unmaps it again, so an access after the owner is released
// faults, and an owner retained past the call leaves the VMO mapped. EndpointClient relies on this
// to keep VMOs mapped while copies are in flight.
TEST_F(FidlRequestMemoryTest, MappedVmoOwnerHeldAcrossAccess) {
  constexpr fuchsia_hardware_usb_request::VmoId kVmoId = 1;
  constexpr size_t kSize = 16;
  zx::vmo vmo;
  ASSERT_EQ(zx::vmo::create(kSize, 0, &vmo), ZX_OK);
  usb::FidlRequest req;
  req.add_vmo_id(kVmoId, kSize);

  size_t lookups = 0;
  auto get_mapped =
      [&](fuchsia_hardware_usb_request::VmoId vmo_id) -> zx::result<usb::internal::MappedVmo> {
    if (vmo_id != kVmoId) {
      return zx::error(ZX_ERR_NOT_FOUND);
    }
    zx_vaddr_t addr;
    if (zx_status_t status =
            zx::vmar::root_self()->map(ZX_VM_PERM_READ | ZX_VM_PERM_WRITE, 0, vmo, 0, kSize, &addr);
        status != ZX_OK) {
      return zx::error(status);
    }
    ++lookups;
    return zx::ok(usb::internal::MappedVmo{
        .addr = addr,
        .size = kSize,
        .owner = std::shared_ptr<int>(new int(0),
                                      [addr](int* owner) {
                                        delete owner;
                                        EXPECT_EQ(zx::vmar::root_self()->unmap(addr, kSize), ZX_OK);
                                      }),
    });
  };
  // Expects that the helper call since |lookups_before| looked the mapping up once and released
  // every owner it obtained.
  auto expect_looked_up_and_released = [&](size_t lookups_before) {
    EXPECT_EQ(lookups, lookups_before + 1u);
    zx_info_vmo_t info = {};
    ASSERT_EQ(vmo.get_info(ZX_INFO_VMO, &info, sizeof(info), nullptr, nullptr), ZX_OK);
    EXPECT_EQ(info.num_mappings, 0u);
  };

  std::vector<uint8_t> src(kSize);
  std::iota(src.begin(), src.end(), 1);
  size_t lookups_before = lookups;
  std::vector<size_t> copied = req.CopyTo(0, src.data(), src.size(), get_mapped);
  ASSERT_EQ(copied.size(), 1u);
  EXPECT_EQ(copied[0], kSize);
  expect_looked_up_and_released(lookups_before);

  std::vector<uint8_t> dst(kSize, 0);
  lookups_before = lookups;
  std::vector<size_t> read = req.CopyFrom(0, dst.data(), dst.size(), get_mapped);
  ASSERT_EQ(read.size(), 1u);
  EXPECT_EQ(dst, src);
  expect_looked_up_and_released(lookups_before);

  lookups_before = lookups;
  EXPECT_EQ(req.CacheFlush(get_mapped), ZX_OK);
  expect_looked_up_and_released(lookups_before);

  lookups_before = lookups;
  EXPECT_EQ(req.CacheFlushInvalidate(get_mapped), ZX_OK);
  expect_looked_up_and_released(lookups_before);

  // The cached variants must keep the mapping alive across both the cache maintenance pass and the
  // copy, even though they look it up only once.
  const std::vector<uint8_t> src2(kSize, 0xa5);
  lookups_before = lookups;
  ASSERT_TRUE(req.CachedCopyTo(0, src2.data(), src2.size(), get_mapped).is_ok());
  expect_looked_up_and_released(lookups_before);

  std::vector<uint8_t> dst2(kSize, 0);
  lookups_before = lookups;
  ASSERT_TRUE(req.CachedCopyFrom(0, dst2.data(), dst2.size(), get_mapped).is_ok());
  EXPECT_EQ(dst2, src2);
  expect_looked_up_and_released(lookups_before);
}

// Verifies offset slicing and byte boundary constraints on fixed-size VMO allocations.
TEST_F(FidlRequestMemoryTest, BoundariesAndSlicing) {
  usb::FidlRequest req;
  // Buffer allocation: 32 bytes. Region size: 24 bytes. Offset within buffer: 4
  AddBuffer(req, 32, 24, 4);

  // Verify that exactly 24 bytes can be written.
  std::vector<uint8_t> src(64, 0xAB);
  // Copying 25 bytes should only copy 24
  auto copied = req.CopyTo(0, src.data(), 25, GetMappedCallback());

  ASSERT_EQ(copied.size(), 1u);
  ASSERT_EQ(copied[0], 24u);

  auto& buf = GetBufferData(req, 0);
  // Verify offsets: 0-3 empty, 4-27 0xAB, 28-31 empty
  // kVmoId backing VMO was pre-allocated to 32 bytes in AddBuffer, and must retain its 32-byte
  // capacity.
  ASSERT_EQ(buf.size(), 32u);
  EXPECT_EQ(buf[3], 0);
  EXPECT_EQ(buf[4], 0xAB);
  EXPECT_EQ(buf[27], 0xAB);
  EXPECT_EQ(buf[28], 0);

  // Offset slicing on the request side: start writing at offset 8 within the region
  std::vector<uint8_t> src2(8, 0xCD);
  copied = req.CopyTo(8, src2.data(), 8, GetMappedCallback());
  ASSERT_EQ(copied.size(), 1u);
  ASSERT_EQ(copied[0], 8u);

  // Start+8 in region maps to Start+4+8 = 12 in the underlying buffer
  EXPECT_EQ(buf[11], 0xAB);
  EXPECT_EQ(buf[12], 0xCD);
  EXPECT_EQ(buf[19], 0xCD);
  EXPECT_EQ(buf[20], 0xAB);
}

// Verifies multi-region scatter-gather copies across adjacent request buffers.
TEST_F(FidlRequestMemoryTest, ScatterGather) {
  usb::FidlRequest req;
  AddBuffer(req, 10, 10, 0);
  AddBuffer(req, 10, 10, 0);
  AddBuffer(req, 10, 10, 0);

  std::vector<uint8_t> src(30);
  std::iota(src.begin(), src.end(), 1);

  // Copy 25 bytes. Should fill first two completely, and half of the third.
  auto copied = req.CopyTo(0, src.data(), 25, GetMappedCallback());
  ASSERT_EQ(copied.size(), 3u);
  EXPECT_EQ(copied[0], 10u);
  EXPECT_EQ(copied[1], 10u);
  EXPECT_EQ(copied[2], 5u);

  auto& buf0 = GetBufferData(req, 0);
  EXPECT_EQ(buf0[9], 10);

  auto& buf1 = GetBufferData(req, 1);
  EXPECT_EQ(buf1[0], 11);
  EXPECT_EQ(buf1[9], 20);

  auto& buf2 = GetBufferData(req, 2);
  EXPECT_EQ(buf2.size(), 10u);
  EXPECT_EQ(req.request().data()->at(2).size().value(), 10u);
  EXPECT_EQ(buf2[0], 21);
  EXPECT_EQ(buf2[4], 25);
  EXPECT_EQ(buf2[5], 0);

  std::vector<uint8_t> dst(25, 0);
  auto read = req.CopyFrom(0, dst.data(), 25, GetMappedCallback());
  ASSERT_EQ(read.size(), 3u);
  EXPECT_EQ(read[0], 10u);
  EXPECT_EQ(read[1], 10u);
  EXPECT_EQ(read[2], 5u);

  std::vector<uint8_t> expected_read(25);
  std::iota(expected_read.begin(), expected_read.end(), 1);
  EXPECT_EQ(expected_read, dst);
}

// Verifies copy behavior on zero-length regions and out-of-bounds offsets.
TEST_F(FidlRequestMemoryTest, ZeroLengthAndOutOfBounds) {
  usb::FidlRequest req;
  AddBuffer(req, 5, 0, 5);  // Zero size region

  std::vector<uint8_t> src(10, 0xFF);
  auto copied = req.CopyTo(0, src.data(), 10, GetMappedCallback());

  ASSERT_EQ(copied.size(), 1u);
  EXPECT_EQ(copied[0], 0u);

  // Test Out of Bounds cur_offset
  usb::FidlRequest req_oob;
  AddBuffer(req_oob, 10, 10, 0);
  auto copied_oob = req_oob.CopyTo(15, src.data(), 5, GetMappedCallback());
  ASSERT_EQ(copied_oob.size(), 1u);
  EXPECT_EQ(copied_oob[0], 0u);

  std::vector<uint8_t> dst(10, 0);
  // Test Out of Bounds cur_offset for CopyFrom
  auto read_oob = req_oob.CopyFrom(15, dst.data(), 5, GetMappedCallback());
  ASSERT_EQ(read_oob.size(), 1u);
  EXPECT_EQ(read_oob[0], 0u);

  // Test Zero size region for CopyFrom
  auto read_zero = req.CopyFrom(0, dst.data(), 10, GetMappedCallback());
  ASSERT_EQ(read_zero.size(), 1u);
  EXPECT_EQ(read_zero[0], 0u);
}

// Verifies that request copy operations skip past intermediate preceding buffers when cur_offset
// spans past them.
TEST_F(FidlRequestMemoryTest, IntermediateBufferSkipping) {
  usb::FidlRequest req;
  AddBuffer(req, 10, 10, 0);
  AddBuffer(req, 10, 10, 0);
  AddBuffer(req, 10, 10, 0);

  std::vector<uint8_t> src(5, 0xAA);
  // cur_offset=25. Skips buf 0 (10 bytes) and buf 1 (10 bytes), starts at offset 5 in buf 2, writes
  // 5 bytes.
  auto copied = req.CopyTo(25, src.data(), 5, GetMappedCallback());
  ASSERT_EQ(copied.size(), 3u);
  EXPECT_EQ(copied[0], 0u);
  EXPECT_EQ(copied[1], 0u);
  EXPECT_EQ(copied[2], 5u);

  auto& buf0 = GetBufferData(req, 0);
  EXPECT_EQ(buf0[9], 0);

  auto& buf1 = GetBufferData(req, 1);
  EXPECT_EQ(buf1[9], 0);

  auto& buf2 = GetBufferData(req, 2);
  EXPECT_EQ(buf2[4], 0);
  EXPECT_EQ(buf2[5], 0xAA);
  EXPECT_EQ(buf2[9], 0xAA);
}

// Verifies out-of-bounds error handling (ZX_ERR_OUT_OF_RANGE) for CacheFlush and
// CacheFlushInvalidate across request-level capacity bounds.
TEST_F(FidlRequestMemoryTest, CacheHelperValidation) {
  usb::FidlRequest req;
  AddBuffer(req, 10, 15, 0);

  // Request-level capacity bounds check (offset 20 + size 5 exceeds capacity 15).
  zx_status_t res = req.CacheFlush(GetMappedCallback(), 20, 5);
  EXPECT_EQ(res, ZX_ERR_OUT_OF_RANGE);

  usb::FidlRequest req2;
  // Cache check for OOB offset
  AddBuffer(req2, 10, 5, 15);
  res = req2.CacheFlush(GetMappedCallback(), 20, 5);
  EXPECT_EQ(res, ZX_ERR_OUT_OF_RANGE);

  // Cache check for invalidation
  res = req2.CacheFlushInvalidate(GetMappedCallback(), 20, 5);
  EXPECT_EQ(res, ZX_ERR_OUT_OF_RANGE);
}

using FidlRequestMemorySimpleTest = FidlRequestMemoryTest;

// Verifies that mapping errors from GetMappedCallback gracefully return 0 copied bytes.
TEST_F(FidlRequestMemorySimpleTest, GetMappedErrorPropagation) {
  usb::FidlRequest req;
  mocked_vmos_[1] = std::vector<uint8_t>(10, 0);
  req.add_vmo_id(1, 10, 0);

  auto error_callback =
      [](fuchsia_hardware_usb_request::VmoId /*vmo_id*/) -> zx::result<usb::internal::MappedVmo> {
    return zx::error(ZX_ERR_BAD_STATE);
  };

  std::vector<uint8_t> src(10, 0xBB);
  auto copied = req.CopyTo(0, src.data(), 10, error_callback);
  ASSERT_EQ(copied.size(), 1u);
  EXPECT_EQ(copied[0], 0u);

  std::vector<uint8_t> dst(10, 0);
  auto read = req.CopyFrom(0, dst.data(), 10, error_callback);
  ASSERT_EQ(read.size(), 1u);
  EXPECT_EQ(read[0], 0u);
}

// Verifies that empty requests report length 0 and return empty copy results without crashing on
// clear_buffers() or reset_buffers().
TEST_F(FidlRequestMemorySimpleTest, EmptyRequestHandling) {
  usb::FidlRequest req;
  EXPECT_EQ(req.length(), 0u);

  req.clear_buffers();
  req.reset_buffers(GetMappedCallback());
  EXPECT_EQ(req.length(), 0u);

  std::vector<uint8_t> src(16, 0xAB);
  auto copied = req.CopyTo(0, src.data(), 16, GetMappedCallback());
  EXPECT_TRUE(copied.empty());

  std::vector<uint8_t> dst(16, 0);
  auto read = req.CopyFrom(0, dst.data(), 16, GetMappedCallback());
  EXPECT_TRUE(read.empty());
}

// Verifies that length() correctly computes total payload length for kVmoId buffers larger than
// 1024 bytes (e.g. MTUs 1514B, 2048B, and jumbo frames).
TEST_F(FidlRequestMemorySimpleTest, LengthWithLargeVmoTest) {
  usb::FidlRequest req;
  mocked_vmos_[0] = std::vector<uint8_t>(4096, 0);
  req.add_vmo_id(0, 1514, 0);
  EXPECT_EQ(req.length(), 1514u);

  usb::FidlRequest jumbo_req;
  mocked_vmos_[1] = std::vector<uint8_t>(16384, 0);
  jumbo_req.add_vmo_id(1, 9000, 0);
  EXPECT_EQ(jumbo_req.length(), 9000u);
}

// Verifies that CachedCopyFrom succeeds on kVmoId payloads larger than 1024 bytes without returning
// ZX_ERR_OUT_OF_RANGE.
TEST_F(FidlRequestMemorySimpleTest, CachedCopyFromWithLargeVmoTest) {
  usb::FidlRequest req;
  mocked_vmos_[0] = std::vector<uint8_t>(2048, 0x5A);
  req.add_vmo_id(0, 1514, 0);

  std::vector<uint8_t> dst(1514, 0);
  auto res = req.CachedCopyFrom(0, dst.data(), 1514, GetMappedCallback());
  ASSERT_TRUE(res.is_ok());
  EXPECT_EQ((*res)[0], 1514u);
  EXPECT_EQ(dst[0], 0x5A);
  EXPECT_EQ(dst[1513], 0x5A);
}

// Verifies length calculation when a kVmoId buffer has an omitted size field.
TEST_F(FidlRequestMemorySimpleTest, LengthWithUnresolvedVmoSizeTest) {
  fuchsia_hardware_usb_request::Request request;
  request.data().emplace().emplace_back().vmo_id(0).offset(0);  // size is intentionally omitted
  usb::FidlRequest fidl_request(std::move(request));
  EXPECT_EQ(fidl_request.length(), 0u);
}

// Verifies that CachedCopyTo and CachedCopyFrom resolve a single VMO ID once across copy and cache
// maintenance.
TEST_F(FidlRequestMemorySimpleTest, CachedCopySingleVmoResolvesOnce) {
  usb::FidlRequest req;
  mocked_vmos_[7] = std::vector<uint8_t>(64, 0);
  req.add_vmo_id(7, 64, 0);

  size_t lookups = 0;
  auto counting_get_mapped =
      [&](fuchsia_hardware_usb_request::VmoId vmo_id) -> zx::result<usb::internal::MappedVmo> {
    ++lookups;
    return GetMappedCallback()(vmo_id);
  };

  std::vector<uint8_t> src(32, 0x3C);
  auto write_res = req.CachedCopyTo(0, src.data(), src.size(), counting_get_mapped);
  ASSERT_TRUE(write_res.is_ok());
  EXPECT_EQ(lookups, 1u);

  std::vector<uint8_t> dst(32, 0);
  auto read_res = req.CachedCopyFrom(0, dst.data(), dst.size(), counting_get_mapped);
  ASSERT_TRUE(read_res.is_ok());
  EXPECT_EQ(lookups, 2u);
  EXPECT_EQ(dst, src);
}

// Verifies that CachedCopyTo and CachedCopyFrom handle multi-VMO scatter-gather requests cleanly
// without aliasing cached mappings across different VMO IDs.
TEST_F(FidlRequestMemorySimpleTest, CachedCopyMultiVmoTest) {
  usb::FidlRequest req;
  mocked_vmos_[1] = std::vector<uint8_t>(16, 0);
  mocked_vmos_[2] = std::vector<uint8_t>(16, 0);
  req.add_vmo_id(1, 16, 0);
  req.add_vmo_id(2, 16, 0);

  std::vector<uint8_t> src(32);
  for (size_t i = 0; i < src.size(); ++i) {
    src[i] = static_cast<uint8_t>(i + 1);
  }
  auto write_res = req.CachedCopyTo(0, src.data(), src.size(), GetMappedCallback());
  ASSERT_TRUE(write_res.is_ok());
  ASSERT_EQ(write_res->size(), 2u);
  EXPECT_EQ((*write_res)[0], 16u);
  EXPECT_EQ((*write_res)[1], 16u);

  std::vector<uint8_t> dst(32, 0);
  auto read_res = req.CachedCopyFrom(0, dst.data(), dst.size(), GetMappedCallback());
  ASSERT_TRUE(read_res.is_ok());
  ASSERT_EQ(read_res->size(), 2u);
  EXPECT_EQ((*read_res)[0], 16u);
  EXPECT_EQ((*read_res)[1], 16u);
  EXPECT_EQ(dst, src);
}

}  // namespace
