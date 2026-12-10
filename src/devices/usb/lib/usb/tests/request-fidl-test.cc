// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "usb/request-fidl.h"

#include <lib/fit/defer.h>
#include <lib/zx/vmar.h>

#include <limits>
#include <memory>

#include <zxtest/zxtest.h>

namespace {

zx::result<usb::internal::MappedVmo> MakeErrorMock(fuchsia_hardware_usb_request::VmoId) {
  return zx::error(ZX_ERR_NOT_SUPPORTED);
}

// Verifies default construction and destruction of empty FidlRequest objects.
TEST(RequestFidlTest, EmptyRequestTest) {
  fuchsia_hardware_usb_request::Request request;
  usb::FidlRequest fidl_request(std::move(request));
}

// Verifies total payload length aggregation across multiple kVmoId buffer regions.
TEST(RequestFidlTest, LengthTest) {
  usb::FidlRequest fidl_request;
  fidl_request.add_vmo_id(0, 16, 0).add_vmo_id(1, 16, 0);

  EXPECT_EQ(fidl_request.length(), 32);
}

// Verifies that clear_buffers() resets payload size to 0 on kVmoId buffers for transfer recycling.
TEST(RequestFidlTest, ClearBuffersVmoIdTest) {
  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(zx_system_get_page_size(), 0, &vmo));
  uintptr_t mapped_addr = 0;
  ASSERT_OK(zx::vmar::root_self()->map(ZX_VM_PERM_READ | ZX_VM_PERM_WRITE, 0, vmo, 0,
                                       zx_system_get_page_size(), &mapped_addr));
  auto unmap_guard = fit::defer([mapped_addr]() {
    EXPECT_OK(zx::vmar::root_self()->unmap(mapped_addr, zx_system_get_page_size()));
  });
  auto get_mapped =
      [mapped_addr](
          fuchsia_hardware_usb_request::VmoId vmo_id) -> zx::result<usb::internal::MappedVmo> {
    return zx::ok(usb::internal::MappedVmo{mapped_addr, zx_system_get_page_size()});
  };

  usb::FidlRequest fidl_request;
  // Transfer #1: Simulate an initial 86-byte transfer on a kVmoId buffer.
  fidl_request.add_vmo_id(0, 86, 0);

  // Transfer #2: Clear buffers and try to copy 235 bytes into the kVmoId request.
  fidl_request.clear_buffers();
  ASSERT_EQ(fidl_request->data()->at(0).size().value_or(999), 0u);

  std::vector<uint8_t> src(235, 0xAB);
  auto copied = fidl_request.CopyTo(0, src.data(), 235, get_mapped);

  ASSERT_EQ(copied.size(), 1u);
  EXPECT_EQ(copied[0], 235u);
}

// Verifies FidlRequestPool allocation, recycling, and lifecycle management.
TEST(RequestFidlTest, PoolTest) {
  usb::FidlRequestPool pool;
  EXPECT_TRUE(pool.Empty());

  pool.Add(usb::FidlRequest(usb::EndpointType::BULK));
  EXPECT_TRUE(pool.Full());
  usb::FidlRequest control(usb::EndpointType::CONTROL);
  control.add_vmo_id(9, 2, 0).add_vmo_id(1, 4, 0);
  pool.Add(std::move(control));
  EXPECT_TRUE(pool.Full());

  {
    auto req = pool.Get();
    EXPECT_TRUE(req.has_value());
    EXPECT_FALSE(pool.Empty());
    EXPECT_FALSE(pool.Full());
    EXPECT_EQ(req->request().information()->Which(),
              fuchsia_hardware_usb_request::RequestInfo::Tag::kBulk);

    pool.Put(std::move(*req));
    EXPECT_TRUE(pool.Full());
  }

  {
    auto req = pool.Get();
    EXPECT_TRUE(req.has_value());
    EXPECT_FALSE(pool.Empty());
    EXPECT_FALSE(pool.Full());
    EXPECT_EQ(req->request().information()->Which(),
              fuchsia_hardware_usb_request::RequestInfo::Tag::kControl);
    EXPECT_EQ(req->request().data()->size(), 2);
    EXPECT_EQ(req->request().data()->at(0).vmo_id().value(), 9);
    EXPECT_EQ(req->request().data()->at(0).size(), 2);
    EXPECT_EQ(req->request().data()->at(0).offset(), 0);
    EXPECT_EQ(req->request().data()->at(1).vmo_id().value(), 1);
    EXPECT_EQ(req->request().data()->at(1).size(), 4);
    EXPECT_EQ(req->request().data()->at(1).offset(), 0);
  }

  {
    auto req = pool.Remove();
    EXPECT_TRUE(req.has_value());
    EXPECT_TRUE(pool.Empty());

    pool.Put(std::move(*req));
    EXPECT_TRUE(pool.Full());
  }

  {
    auto req = pool.Remove();
    EXPECT_TRUE(req.has_value());
    EXPECT_TRUE(pool.Empty());
  }

  {
    auto req = pool.Remove();
    EXPECT_FALSE(req.has_value());
  }

  // Make sure that we are able to destruct even with requests sitting in the pool.
  pool.Add(usb::FidlRequest(usb::EndpointType::BULK));
  EXPECT_TRUE(pool.Full());
}

// Verifies CachedCopyTo, CachedCopyFrom, zero-length copies, and mapping error propagation.
TEST(RequestFidlTest, CopyAndCacheTest) {
  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(zx_system_get_page_size(), 0, &vmo));
  uintptr_t mapped_addr = 0;
  ASSERT_OK(zx::vmar::root_self()->map(ZX_VM_PERM_READ | ZX_VM_PERM_WRITE, 0, vmo, 0,
                                       zx_system_get_page_size(), &mapped_addr));
  auto unmap_guard = fit::defer([mapped_addr]() {
    EXPECT_OK(zx::vmar::root_self()->unmap(mapped_addr, zx_system_get_page_size()));
  });
  auto get_mapped =
      [mapped_addr](
          fuchsia_hardware_usb_request::VmoId vmo_id) -> zx::result<usb::internal::MappedVmo> {
    return zx::ok(usb::internal::MappedVmo{mapped_addr, zx_system_get_page_size()});
  };

  usb::FidlRequest fidl_request;
  fidl_request.add_vmo_id(0, 16, 0);

  uint8_t write_data[32] = {1,  2,  3,  4,  5,  6,  7,  8,  9,  10, 11, 12, 13, 14, 15, 16,
                            17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32};
  auto cp_res = fidl_request.CachedCopyTo(0, write_data, 16, get_mapped);
  ASSERT_OK(cp_res.status_value());
  ASSERT_EQ(cp_res.value().size(), 1u);
  EXPECT_EQ(cp_res.value()[0], 16u);

  uint8_t read_data[32] = {};
  cp_res = fidl_request.CachedCopyFrom(0, read_data, 16, get_mapped);
  ASSERT_OK(cp_res.status_value());
  ASSERT_EQ(cp_res.value().size(), 1u);
  EXPECT_EQ(cp_res.value()[0], 16u);
  EXPECT_BYTES_EQ(read_data, write_data, 16);

  // Zero-length copies.
  cp_res = fidl_request.CachedCopyTo(0, write_data, 0, get_mapped);
  ASSERT_OK(cp_res.status_value());
  ASSERT_EQ(cp_res.value().size(), 1u);
  EXPECT_EQ(cp_res.value()[0], 0u);
  cp_res = fidl_request.CachedCopyFrom(0, read_data, 0, get_mapped);
  ASSERT_OK(cp_res.status_value());
  ASSERT_EQ(cp_res.value().size(), 1u);
  EXPECT_EQ(cp_res.value()[0], 0u);

  // Out-of-bounds offset test.
  cp_res = fidl_request.CachedCopyTo(100, write_data, 16, get_mapped);
  ASSERT_STATUS(cp_res.status_value(), ZX_ERR_OUT_OF_RANGE);
  cp_res = fidl_request.CachedCopyFrom(100, read_data, 16, get_mapped);
  ASSERT_STATUS(cp_res.status_value(), ZX_ERR_OUT_OF_RANGE);

  // Scatter-Gather multi-region test.
  usb::FidlRequest sg_request;
  sg_request.add_vmo_id(0, 16, 0).add_vmo_id(0, 16, 16);
  cp_res = sg_request.CachedCopyTo(0, write_data, 32, get_mapped);
  ASSERT_OK(cp_res.status_value());
  ASSERT_EQ(cp_res.value().size(), 2u);
  EXPECT_EQ(cp_res.value()[0], 16u);
  EXPECT_EQ(cp_res.value()[1], 16u);

  memset(read_data, 0, sizeof(read_data));
  cp_res = sg_request.CachedCopyFrom(0, read_data, 32, get_mapped);
  ASSERT_OK(cp_res.status_value());
  ASSERT_EQ(cp_res.value().size(), 2u);
  EXPECT_EQ(cp_res.value()[0], 16u);
  EXPECT_EQ(cp_res.value()[1], 16u);
  EXPECT_BYTES_EQ(read_data, write_data, 32);

  // Mapping error propagation test.
  auto bad_get_mapped =
      [](fuchsia_hardware_usb_request::VmoId vmo_id) -> zx::result<usb::internal::MappedVmo> {
    return zx::error(ZX_ERR_BAD_HANDLE);
  };
  cp_res = fidl_request.CachedCopyTo(0, write_data, 16, bad_get_mapped);
  ASSERT_STATUS(cp_res.status_value(), ZX_ERR_BAD_HANDLE);
  cp_res = fidl_request.CachedCopyFrom(0, read_data, 16, bad_get_mapped);
  ASSERT_STATUS(cp_res.status_value(), ZX_ERR_BAD_HANDLE);
}

// Verifies partial slice flushing, selective get_mapped callbacks, and scatter-gather cache
// flushes.
TEST(RequestFidlTest, RangeCacheFlushTest) {
  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(zx_system_get_page_size(), 0, &vmo));
  uintptr_t mapped_addr = 0;
  ASSERT_OK(zx::vmar::root_self()->map(ZX_VM_PERM_READ | ZX_VM_PERM_WRITE, 0, vmo, 0,
                                       zx_system_get_page_size(), &mapped_addr));
  auto unmap_guard = fit::defer([mapped_addr]() {
    EXPECT_OK(zx::vmar::root_self()->unmap(mapped_addr, zx_system_get_page_size()));
  });
  auto get_mapped =
      [mapped_addr](
          fuchsia_hardware_usb_request::VmoId vmo_id) -> zx::result<usb::internal::MappedVmo> {
    return zx::ok(usb::internal::MappedVmo{mapped_addr, zx_system_get_page_size()});
  };

  // 1. Flushing a partial slice of a VMO buffer.
  usb::FidlRequest fidl_request;
  fidl_request.add_vmo_id(0, 64, 0);
  EXPECT_OK(fidl_request.CacheFlush(get_mapped, 16, 32));
  EXPECT_OK(fidl_request.CacheFlushInvalidate(get_mapped, 16, 32));

  // 2. Selective get_mapped to verify untouched preceding and subsequent regions are skipped.
  usb::FidlRequest sg_request;
  sg_request.add_vmo_id(0, 16, 0).add_vmo_id(1, 16, 16).add_vmo_id(2, 16, 32);
  auto get_mapped_selective =
      [mapped_addr](
          fuchsia_hardware_usb_request::VmoId vmo_id) -> zx::result<usb::internal::MappedVmo> {
    if (vmo_id == 1) {
      return zx::ok(usb::internal::MappedVmo{mapped_addr, zx_system_get_page_size()});
    }
    return zx::error(ZX_ERR_BAD_STATE);
  };
  // Only flushing buffer 1 (offset 16 to 32) should succeed without querying buffer 0 or 2.
  EXPECT_OK(sg_request.CacheFlush(get_mapped_selective, 16, 16));
  EXPECT_OK(sg_request.CacheFlushInvalidate(get_mapped_selective, 16, 16));
  // Flushing buffer 0 or 2 should fail.
  EXPECT_STATUS(sg_request.CacheFlush(get_mapped_selective, 0, 16), ZX_ERR_BAD_STATE);
  EXPECT_STATUS(sg_request.CacheFlushInvalidate(get_mapped_selective, 0, 16), ZX_ERR_BAD_STATE);
  EXPECT_STATUS(sg_request.CacheFlush(get_mapped_selective, 32, 16), ZX_ERR_BAD_STATE);
  EXPECT_STATUS(sg_request.CacheFlushInvalidate(get_mapped_selective, 32, 16), ZX_ERR_BAD_STATE);

  // 3. Flushing across multiple scatter-gather VMO regions.
  EXPECT_OK(sg_request.CacheFlush(get_mapped, 8, 32));
  EXPECT_OK(sg_request.CacheFlushInvalidate(get_mapped, 8, 32));

  // 4. Zero-length and out-of-bounds bounds.
  EXPECT_OK(fidl_request.CacheFlush(get_mapped, 0, 0));
  EXPECT_OK(fidl_request.CacheFlushInvalidate(get_mapped, 0, 0));
  EXPECT_OK(fidl_request.CacheFlush(get_mapped, 10, 0));
  EXPECT_OK(fidl_request.CacheFlushInvalidate(get_mapped, 10, 0));
  // Out of bounds offset.
  EXPECT_STATUS(fidl_request.CacheFlush(get_mapped, 1000, 16), ZX_ERR_OUT_OF_RANGE);
  EXPECT_STATUS(fidl_request.CacheFlushInvalidate(get_mapped, 1000, 16), ZX_ERR_OUT_OF_RANGE);
  // Partial out of bounds size (starts in bounds, exceeds total length).
  EXPECT_OK(fidl_request.CacheFlush(get_mapped, 48, 100));
  EXPECT_OK(fidl_request.CacheFlushInvalidate(get_mapped, 48, 100));

  // 5. Zero-length buffer region skipping.
  usb::FidlRequest mixed_request;
  mixed_request.add_vmo_id(0, 16, 0).add_vmo_id(0, 0, 16).add_vmo_id(0, 16, 32);
  auto get_mapped_mixed =
      [mapped_addr](
          fuchsia_hardware_usb_request::VmoId vmo_id) -> zx::result<usb::internal::MappedVmo> {
    return zx::ok(usb::internal::MappedVmo{mapped_addr, zx_system_get_page_size()});
  };
  EXPECT_OK(mixed_request.CacheFlush(get_mapped_mixed, 0, 32));
  EXPECT_OK(mixed_request.CacheFlushInvalidate(get_mapped_mixed, 0, 32));
}

// Verifies that CopyTo gracefully fails (0 bytes copied) on buffer regions missing a vmo_id.
TEST(RequestFidlTest, EmptyBufferCrashTest) {
  fuchsia_hardware_usb_request::Request request;
  request.data().emplace().emplace_back().offset(0).size(16);
  usb::FidlRequest fidl_request(std::move(request));

  std::vector<uint8_t> src(16, 0xAB);
  // This must not crash, it should just return 0 bytes copied or gracefully fail
  auto copied = fidl_request.CopyTo(0, src.data(), 16, MakeErrorMock);

  ASSERT_EQ(copied.size(), 1u);
  EXPECT_EQ(copied[0], 0u);
}

// Verifies that CacheFlush returns ZX_ERR_INVALID_ARGS if a kVmoId region omits its size field.
TEST(RequestFidlTest, MissingRegionSizeGracefulFailure) {
  fuchsia_hardware_usb_request::Request request;
  request.data().emplace().emplace_back().vmo_id(0).offset(0);
  usb::FidlRequest fidl_request(std::move(request));
  EXPECT_EQ(ZX_ERR_INVALID_ARGS,
            fidl_request.CacheFlush(
                [](fuchsia_hardware_usb_request::VmoId) -> zx::result<usb::internal::MappedVmo> {
                  return zx::ok(usb::internal::MappedVmo{0x1000, 16});
                }));
}

TEST(RequestFidlTest, MissingRegionOffsetDefaultsToZero) {
  std::vector<uint8_t> backing(16, 0xAB);
  fuchsia_hardware_usb_request::Request request;
  request.data().emplace().emplace_back().vmo_id(0).size(backing.size());
  usb::FidlRequest fidl_request(std::move(request));
  auto get_mapped =
      [&](fuchsia_hardware_usb_request::VmoId) -> zx::result<usb::internal::MappedVmo> {
    return zx::ok(
        usb::internal::MappedVmo{reinterpret_cast<zx_vaddr_t>(backing.data()), backing.size()});
  };
  EXPECT_EQ(ZX_OK, fidl_request.CacheFlush(get_mapped));
  EXPECT_EQ(ZX_OK, fidl_request.CacheFlushInvalidate(get_mapped));
}

// Verifies that CacheFlushInvalidate continues iterating scatter-gather regions after an error.
TEST(RequestFidlTest, CacheFlushInvalidateContinuationTest) {
  fuchsia_hardware_usb_request::Request request;
  request.data().emplace();
  request.data()->emplace_back().vmo_id(1).offset(100).size(100);
  request.data()->emplace_back().vmo_id(2).offset(0).size(10);
  usb::FidlRequest fidl_request(std::move(request));

  std::vector<uint8_t> valid_memory1(1000);
  std::vector<uint8_t> valid_memory2(1000);
  bool second_processed = false;
  auto status = fidl_request.CacheFlushInvalidate(
      [&](fuchsia_hardware_usb_request::VmoId vmo_id) -> zx::result<usb::internal::MappedVmo> {
        if (vmo_id == 1)
          return zx::ok(
              usb::internal::MappedVmo{reinterpret_cast<zx_vaddr_t>(valid_memory1.data()), 10});
        if (vmo_id == 2) {
          second_processed = true;
          return zx::ok(
              usb::internal::MappedVmo{reinterpret_cast<zx_vaddr_t>(valid_memory2.data()), 100});
        }
        return zx::error(ZX_ERR_NOT_FOUND);
      });

  EXPECT_STATUS(status, ZX_ERR_OUT_OF_RANGE);
  EXPECT_TRUE(second_processed);
}

// Verifies that CopyTo returns 0 bytes copied when region offset overflows.
TEST(RequestFidlTest, CopyToOverflowTest) {
  fuchsia_hardware_usb_request::Request request;
  request.data()
      .emplace()
      .emplace_back()
      .vmo_id(0)
      .offset(std::numeric_limits<uint64_t>::max())
      .size(16);
  usb::FidlRequest fidl_request(std::move(request));

  std::vector<uint8_t> src(16, 0xAB);
  auto get_mapped =
      [](fuchsia_hardware_usb_request::VmoId) -> zx::result<usb::internal::MappedVmo> {
    return zx::ok(usb::internal::MappedVmo{0x1000, 16});
  };
  auto copied = fidl_request.CopyTo(0, src.data(), 16, get_mapped);
  ASSERT_EQ(copied.size(), 1u);
  EXPECT_EQ(copied[0], 0u);
}

// Verifies that CopyFrom returns 0 bytes copied when region offset overflows.
TEST(RequestFidlTest, CopyFromOverflowTest) {
  fuchsia_hardware_usb_request::Request request;
  request.data()
      .emplace()
      .emplace_back()
      .vmo_id(0)
      .offset(std::numeric_limits<uint64_t>::max())
      .size(16);
  usb::FidlRequest fidl_request(std::move(request));

  std::vector<uint8_t> dest(16, 0);
  auto get_mapped =
      [](fuchsia_hardware_usb_request::VmoId) -> zx::result<usb::internal::MappedVmo> {
    return zx::ok(usb::internal::MappedVmo{0x1000, 16});
  };
  auto copied = fidl_request.CopyFrom(0, dest.data(), 16, get_mapped);
  ASSERT_EQ(copied.size(), 1u);
  EXPECT_EQ(copied[0], 0u);
}

// Verifies that length() saturates at std::numeric_limits<size_t>::max() when multi-region
// payload sizes overflow 64-bit integers.
TEST(RequestFidlTest, LengthOverflowSaturatesTest) {
  fuchsia_hardware_usb_request::Request request;
  request.data().emplace().emplace_back().vmo_id(1).offset(0).size(
      std::numeric_limits<size_t>::max() - 10);
  request.data()->emplace_back().vmo_id(2).offset(0).size(20);
  usb::FidlRequest fidl_request(std::move(request));

  EXPECT_EQ(fidl_request.length(), std::numeric_limits<size_t>::max());
}

// Verifies that capacity() saturates at std::numeric_limits<size_t>::max() when multi-region
// capacities overflow 64-bit integers.
TEST(RequestFidlTest, CapacityOverflowSaturatesTest) {
  fuchsia_hardware_usb_request::Request request;
  request.data().emplace().emplace_back().vmo_id(1).offset(0).size(
      std::numeric_limits<size_t>::max() - 10);
  request.data()->emplace_back().vmo_id(2).offset(0).size(20);
  usb::FidlRequest fidl_request(std::move(request));

  auto get_mapped =
      [](fuchsia_hardware_usb_request::VmoId) -> zx::result<usb::internal::MappedVmo> {
    return zx::ok(usb::internal::MappedVmo{0x1000, std::numeric_limits<size_t>::max()});
  };
  EXPECT_EQ(fidl_request.capacity(get_mapped), std::numeric_limits<size_t>::max());
}

// Verifies that clear_buffers and reset_buffers gracefully handle unpopulated BufferRegions without
// crashing when vmo_id is unset.
TEST(RequestFidlTest, UnpopulatedBufferRegionClearAndResetTest) {
  fuchsia_hardware_usb_request::Request request;
  // Create a BufferRegion with unpopulated vmo_id optional
  request.data().emplace().emplace_back().offset(0).size(16);
  usb::FidlRequest fidl_request(std::move(request));

  fidl_request.clear_buffers();

  auto get_mapped =
      [](fuchsia_hardware_usb_request::VmoId) -> zx::result<usb::internal::MappedVmo> {
    return zx::error(ZX_ERR_NOT_FOUND);
  };
  fidl_request.reset_buffers(get_mapped);
}

// Verifies that reset_buffers() restores full VMO capacity when resetting offset to 0.
TEST(RequestFidlTest, ResetBuffersRestoresFullVmoSizeTest) {
  fuchsia_hardware_usb_request::Request request;
  request.data().emplace().emplace_back().vmo_id(1).offset(20).size(80);
  usb::FidlRequest fidl_request(std::move(request));

  fidl_request.reset_buffers(
      [](fuchsia_hardware_usb_request::VmoId) -> zx::result<usb::internal::MappedVmo> {
        return zx::ok(usb::internal::MappedVmo{0x1000, 100});
      });

  ASSERT_TRUE(fidl_request.request().data().has_value());
  EXPECT_EQ(fidl_request.request().data()->at(0).offset().value_or(0), 0u);
  EXPECT_EQ(fidl_request.request().data()->at(0).size().value_or(0), 100u);
}

// Verifies that CopyTo invokes get_mapped exactly once per kVmoId region.
TEST(RequestFidlTest, CopyToSingleGetMappedLookupPerVmoIdRegionTest) {
  std::vector<uint8_t> vmo0_mem(64, 0);
  std::vector<uint8_t> vmo1_mem(64, 0);
  size_t vmo0_calls = 0;
  size_t vmo1_calls = 0;

  auto get_mapped =
      [&](fuchsia_hardware_usb_request::VmoId vmo_id) -> zx::result<usb::internal::MappedVmo> {
    if (vmo_id == 0) {
      vmo0_calls++;
      return zx::ok(
          usb::internal::MappedVmo{reinterpret_cast<zx_vaddr_t>(vmo0_mem.data()), vmo0_mem.size()});
    }
    if (vmo_id == 1) {
      vmo1_calls++;
      return zx::ok(
          usb::internal::MappedVmo{reinterpret_cast<zx_vaddr_t>(vmo1_mem.data()), vmo1_mem.size()});
    }
    return zx::error(ZX_ERR_NOT_FOUND);
  };

  usb::FidlRequest fidl_request;
  fidl_request.add_vmo_id(0, 16, 0).add_vmo_id(1, 16, 0);

  std::vector<uint8_t> src(32, 0x5A);
  auto copied = fidl_request.CopyTo(0, src.data(), src.size(), get_mapped);
  ASSERT_EQ(copied.size(), 2u);
  EXPECT_EQ(copied[0], 16u);
  EXPECT_EQ(copied[1], 16u);
  EXPECT_EQ(vmo0_calls, 1u);
  EXPECT_EQ(vmo1_calls, 1u);
}

// Verifies that CopyTo and CachedCopyTo skip unpopulated (size == 0) preceding regions at positive
// offsets, while still expanding unpopulated regions when writing at local offset 0.
TEST(RequestFidlTest, CachedCopyToUnpopulatedPrecedingRegionTest) {
  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(zx_system_get_page_size(), 0, &vmo));
  uintptr_t mapped_addr = 0;
  ASSERT_OK(zx::vmar::root_self()->map(ZX_VM_PERM_READ | ZX_VM_PERM_WRITE, 0, vmo, 0,
                                       zx_system_get_page_size(), &mapped_addr));
  auto unmap_guard = fit::defer([mapped_addr]() {
    EXPECT_OK(zx::vmar::root_self()->unmap(mapped_addr, zx_system_get_page_size()));
  });

  // Region 0 resides in VMO 0 (capacity 100), Region 1 resides in VMO 1 (offset 0, size 50).
  auto get_mapped =
      [mapped_addr](
          fuchsia_hardware_usb_request::VmoId vmo_id) -> zx::result<usb::internal::MappedVmo> {
    if (vmo_id == 0) {
      return zx::ok(usb::internal::MappedVmo{mapped_addr, 100});
    }
    if (vmo_id == 1) {
      return zx::ok(usb::internal::MappedVmo{mapped_addr + 100, 100});
    }
    return zx::error(ZX_ERR_NOT_FOUND);
  };

  // Region 0 is unpopulated (size == 0, capacity 100); Region 1 is populated (size == 50).
  usb::FidlRequest req;
  req.add_vmo_id(0, 0, 0).add_vmo_id(1, 50, 0);

  std::vector<uint8_t> src(125, 0xCC);
  memset(reinterpret_cast<void*>(mapped_addr), 0, 200);

  // 1. Offset 100 exceeds populated length (50). CopyTo skips unpopulated Region 0 as 0-length,
  // sees cur_offset (100) >= Region 1 capacity (50), writes 0 bytes, and CachedCopyTo returns
  // ZX_ERR_OUT_OF_RANGE without leaving dirty unflushed bytes in Region 1.
  auto res_oob = req.CachedCopyTo(100, src.data(), 25, get_mapped);
  EXPECT_STATUS(res_oob.status_value(), ZX_ERR_OUT_OF_RANGE);
  for (size_t i = 0; i < 200; ++i) {
    EXPECT_EQ(reinterpret_cast<const uint8_t*>(mapped_addr)[i], 0u);
  }

  // 2. Offset 25 skips unpopulated Region 0 as 0-length, writes 25 bytes at offset 25 of Region 1,
  // and flushes Region 1[25..50) cleanly.
  auto res_mid = req.CachedCopyTo(25, src.data(), 25, get_mapped);
  ASSERT_OK(res_mid.status_value());
  ASSERT_EQ(res_mid->size(), 2u);
  EXPECT_EQ((*res_mid)[0], 0u);
  EXPECT_EQ((*res_mid)[1], 25u);
  EXPECT_EQ(req->data()->at(0).size().value(), 0u);
  EXPECT_EQ(req->data()->at(1).size().value(), 50u);
  for (size_t i = 0; i < 125; ++i) {
    EXPECT_EQ(reinterpret_cast<const uint8_t*>(mapped_addr)[i], 0u);
  }
  for (size_t i = 125; i < 150; ++i) {
    EXPECT_EQ(reinterpret_cast<const uint8_t*>(mapped_addr)[i], 0xCC);
  }

  // 3. Offset 0 writes at local offset 0 of unpopulated Region 0, expanding Region 0 to its
  // 100-byte capacity and spilling the remaining 25 bytes into Region 1.
  memset(reinterpret_cast<void*>(mapped_addr), 0, 200);
  auto res_zero = req.CachedCopyTo(0, src.data(), 125, get_mapped);
  ASSERT_OK(res_zero.status_value());
  ASSERT_EQ(res_zero->size(), 2u);
  EXPECT_EQ((*res_zero)[0], 100u);
  EXPECT_EQ((*res_zero)[1], 25u);
  EXPECT_EQ(req->data()->at(0).size().value(), 100u);
  EXPECT_EQ(req->data()->at(1).size().value(), 50u);
  for (size_t i = 0; i < 125; ++i) {
    EXPECT_EQ(reinterpret_cast<const uint8_t*>(mapped_addr)[i], 0xCC);
  }
}

// Verifies CopyTo with non-zero request and VMO region offsets across scatter-gather regions.
TEST(RequestFidlTest, ScatterGatherCopyToNonZeroOffsetTest) {
  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(zx_system_get_page_size(), 0, &vmo));
  uintptr_t mapped_addr = 0;
  ASSERT_OK(zx::vmar::root_self()->map(ZX_VM_PERM_READ | ZX_VM_PERM_WRITE, 0, vmo, 0,
                                       zx_system_get_page_size(), &mapped_addr));
  auto unmap_guard = fit::defer([mapped_addr]() {
    EXPECT_OK(zx::vmar::root_self()->unmap(mapped_addr, zx_system_get_page_size()));
  });

  // Region 0 spans VMO 0 bytes [8, 18), Region 1 spans VMO 1 bytes [4, 20).
  auto get_mapped =
      [mapped_addr](
          fuchsia_hardware_usb_request::VmoId vmo_id) -> zx::result<usb::internal::MappedVmo> {
    if (vmo_id == 0) {
      return zx::ok(usb::internal::MappedVmo{mapped_addr, 64});
    }
    if (vmo_id == 1) {
      return zx::ok(usb::internal::MappedVmo{mapped_addr + 64, 64});
    }
    return zx::error(ZX_ERR_NOT_FOUND);
  };

  memset(reinterpret_cast<void*>(mapped_addr), 0, 128);
  usb::FidlRequest req;
  req.add_vmo_id(0, 10, 8).add_vmo_id(1, 16, 4);

  std::vector<uint8_t> src(14);
  for (size_t i = 0; i < src.size(); ++i) {
    src[i] = static_cast<uint8_t>(0x30 + i);
  }

  // Copy 14 bytes starting at request offset 4: writes 6 bytes into VMO 0 [8+4 .. 8+10) and 8
  // bytes into VMO 1 [4 .. 12).
  auto copied = req.CopyTo(4, src.data(), src.size(), get_mapped);
  ASSERT_EQ(copied.size(), 2u);
  EXPECT_EQ(copied[0], 6u);
  EXPECT_EQ(copied[1], 8u);

  const auto* base = reinterpret_cast<const uint8_t*>(mapped_addr);
  for (size_t i = 0; i < 12; ++i) {
    EXPECT_EQ(base[i], 0u);
  }
  for (size_t i = 0; i < 6; ++i) {
    EXPECT_EQ(base[12 + i], src[i]);
  }
  for (size_t i = 0; i < 4; ++i) {
    EXPECT_EQ(base[64 + i], 0u);
  }
  for (size_t i = 0; i < 8; ++i) {
    EXPECT_EQ(base[68 + i], src[6 + i]);
  }
}

// Verifies sequential CopyTo calls do not shrink pre-configured BufferRegion.size().
TEST(RequestFidlTest, SequentialCopyToDoesNotTruncatePayloadSizeTest) {
  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(zx_system_get_page_size(), 0, &vmo));
  uintptr_t mapped_addr = 0;
  ASSERT_OK(zx::vmar::root_self()->map(ZX_VM_PERM_READ | ZX_VM_PERM_WRITE, 0, vmo, 0,
                                       zx_system_get_page_size(), &mapped_addr));
  auto unmap_guard = fit::defer([mapped_addr]() {
    EXPECT_OK(zx::vmar::root_self()->unmap(mapped_addr, zx_system_get_page_size()));
  });
  auto get_mapped =
      [mapped_addr](fuchsia_hardware_usb_request::VmoId) -> zx::result<usb::internal::MappedVmo> {
    return zx::ok(usb::internal::MappedVmo{mapped_addr, zx_system_get_page_size()});
  };

  usb::FidlRequest req;
  req.add_vmo_id(0, 16, 0);

  std::vector<uint8_t> full_data(16, 0xAA);
  auto first = req.CopyTo(0, full_data.data(), full_data.size(), get_mapped);
  ASSERT_EQ(first.size(), 1u);
  EXPECT_EQ(first[0], 16u);
  EXPECT_EQ(req.length(), 16u);

  std::vector<uint8_t> short_patch(8, 0xBB);
  auto second = req.CopyTo(0, short_patch.data(), short_patch.size(), get_mapped);
  ASSERT_EQ(second.size(), 1u);
  EXPECT_EQ(second[0], 8u);
  EXPECT_EQ(req->data()->at(0).size().value(), 16u);
  EXPECT_EQ(req.length(), 16u);

  const auto* base = reinterpret_cast<const uint8_t*>(mapped_addr);
  for (size_t i = 0; i < 8; ++i) {
    EXPECT_EQ(base[i], 0xBB);
  }
  for (size_t i = 8; i < 16; ++i) {
    EXPECT_EQ(base[i], 0xAA);
  }
}

// Verifies that CopyTo and CopyFrom safely return 0 copied bytes when get_mapped returns an error
// for an unmapped kVmoId region.
TEST(RequestFidlTest, UnmappedVmoIdGracefulHandlingTest) {
  fuchsia_hardware_usb_request::Request request;
  request.data().emplace().emplace_back().vmo_id(99).offset(0).size(16);
  usb::FidlRequest fidl_request(std::move(request));

  std::vector<uint8_t> src(16, 0xAB);
  auto copied = fidl_request.CopyTo(0, src.data(), src.size(), MakeErrorMock);
  ASSERT_EQ(copied.size(), 1u);
  EXPECT_EQ(copied[0], 0u);

  std::vector<uint8_t> dst(16, 0);
  auto read = fidl_request.CopyFrom(0, dst.data(), dst.size(), MakeErrorMock);
  ASSERT_EQ(read.size(), 1u);
  EXPECT_EQ(read[0], 0u);
  for (uint8_t byte : dst) {
    EXPECT_EQ(byte, 0u);
  }
}

// Verifies that CopyFrom clamps reads to the actual underlying kVmoId mapped size when the FIDL
// region size exceeds backing capacity.
TEST(RequestFidlTest, CopyFromExceedingBufferCapacityBoundsTest) {
  const size_t page_size = zx_system_get_page_size();
  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(page_size, 0, &vmo));
  uintptr_t mapped_addr = 0;
  ASSERT_OK(zx::vmar::root_self()->map(ZX_VM_PERM_READ | ZX_VM_PERM_WRITE, 0, vmo, 0, page_size,
                                       &mapped_addr));
  auto cleanup = fit::defer([mapped_addr, page_size]() {
    EXPECT_OK(zx::vmar::root_self()->unmap(mapped_addr, page_size));
  });
  memset(reinterpret_cast<void*>(mapped_addr), 0x7E, 64);

  fuchsia_hardware_usb_request::Request vmo_request;
  vmo_request.data().emplace().emplace_back().vmo_id(1).offset(0).size(1000);
  usb::FidlRequest fidl_vmo(std::move(vmo_request));

  auto get_mapped =
      [mapped_addr](fuchsia_hardware_usb_request::VmoId) -> zx::result<usb::internal::MappedVmo> {
    return zx::ok(usb::internal::MappedVmo{mapped_addr, 64});
  };

  std::vector<uint8_t> dst_vmo(1000, 0);
  auto copied_vmo = fidl_vmo.CopyFrom(0, dst_vmo.data(), dst_vmo.size(), get_mapped);
  ASSERT_EQ(copied_vmo.size(), 1u);
  EXPECT_EQ(copied_vmo[0], 64u);
  for (size_t i = 0; i < 64; ++i) {
    EXPECT_EQ(dst_vmo[i], 0x7E);
  }
  for (size_t i = 64; i < dst_vmo.size(); ++i) {
    EXPECT_EQ(dst_vmo[i], 0u);
  }
}

// Verifies that CacheHelper catches integer overflow when region offset, slice offset, and flush
// size wrap around 64-bit bounds.
TEST(RequestFidlTest, CacheHelperIntegerOverflowProtectionTest) {
  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(zx_system_get_page_size(), 0, &vmo));
  uintptr_t mapped_addr = 0;
  ASSERT_OK(zx::vmar::root_self()->map(ZX_VM_PERM_READ | ZX_VM_PERM_WRITE, 0, vmo, 0,
                                       zx_system_get_page_size(), &mapped_addr));
  auto cleanup = fit::defer([mapped_addr]() {
    EXPECT_OK(zx::vmar::root_self()->unmap(mapped_addr, zx_system_get_page_size()));
  });

  fuchsia_hardware_usb_request::Request request;
  request.data()
      .emplace()
      .emplace_back()
      .vmo_id(1)
      .offset(std::numeric_limits<uint64_t>::max() - 10)
      .size(100);
  usb::FidlRequest fidl_request(std::move(request));

  auto get_mapped =
      [mapped_addr](fuchsia_hardware_usb_request::VmoId) -> zx::result<usb::internal::MappedVmo> {
    return zx::ok(usb::internal::MappedVmo{mapped_addr, zx_system_get_page_size()});
  };

  EXPECT_STATUS(fidl_request.CacheFlush(get_mapped), ZX_ERR_OUT_OF_RANGE);
  EXPECT_STATUS(fidl_request.CacheFlushInvalidate(get_mapped), ZX_ERR_OUT_OF_RANGE);
  EXPECT_STATUS(fidl_request.CacheFlush(get_mapped, 20, 10), ZX_ERR_OUT_OF_RANGE);
  EXPECT_STATUS(fidl_request.CacheFlushInvalidate(get_mapped, 20, 10), ZX_ERR_OUT_OF_RANGE);
}

// Verifies that CacheFlushInvalidate records a get_mapped error while continuing iteration across
// remaining scatter-gather regions.
TEST(RequestFidlTest, CacheFlushInvalidateGetMappedErrorContinuationTest) {
  fuchsia_hardware_usb_request::Request request;
  request.data().emplace();
  request.data()->emplace_back().vmo_id(1).offset(0).size(16);
  request.data()->emplace_back().vmo_id(2).offset(0).size(16);
  request.data()->emplace_back().vmo_id(3).offset(0).size(16);
  usb::FidlRequest fidl_request(std::move(request));

  zx::vmo vmo;
  ASSERT_OK(zx::vmo::create(zx_system_get_page_size(), 0, &vmo));
  uintptr_t mapped_addr = 0;
  ASSERT_OK(zx::vmar::root_self()->map(ZX_VM_PERM_READ | ZX_VM_PERM_WRITE, 0, vmo, 0,
                                       zx_system_get_page_size(), &mapped_addr));
  auto cleanup = fit::defer([mapped_addr]() {
    EXPECT_OK(zx::vmar::root_self()->unmap(mapped_addr, zx_system_get_page_size()));
  });

  bool first_processed = false;
  bool third_processed = false;
  auto status = fidl_request.CacheFlushInvalidate(
      [&](fuchsia_hardware_usb_request::VmoId vmo_id) -> zx::result<usb::internal::MappedVmo> {
        if (vmo_id == 1) {
          first_processed = true;
          return zx::ok(usb::internal::MappedVmo{mapped_addr, zx_system_get_page_size()});
        }
        if (vmo_id == 2) {
          return zx::error(ZX_ERR_BAD_HANDLE);
        }
        if (vmo_id == 3) {
          third_processed = true;
          return zx::ok(usb::internal::MappedVmo{mapped_addr, zx_system_get_page_size()});
        }
        return zx::error(ZX_ERR_NOT_FOUND);
      });

  EXPECT_STATUS(status, ZX_ERR_BAD_HANDLE);
  EXPECT_TRUE(first_processed);
  EXPECT_TRUE(third_processed);
}

// Verifies that CacheFlush and CacheFlushInvalidate return ZX_ERR_OUT_OF_RANGE when a near-max
// offset wraps past the request length.
TEST(RequestFidlTest, CacheRangeHelperIntegerOverflowTest) {
  size_t get_mapped_calls = 0;
  auto get_mapped =
      [&](fuchsia_hardware_usb_request::VmoId) -> zx::result<usb::internal::MappedVmo> {
    get_mapped_calls++;
    return zx::error(ZX_ERR_INTERNAL);
  };

  usb::FidlRequest fidl_request;
  fidl_request.add_vmo_id(1, 100, 0);

  const size_t overflow_offset = std::numeric_limits<size_t>::max() - 10;
  EXPECT_STATUS(fidl_request.CacheFlush(get_mapped, overflow_offset, 100), ZX_ERR_OUT_OF_RANGE);
  EXPECT_STATUS(fidl_request.CacheFlushInvalidate(get_mapped, overflow_offset, 100),
                ZX_ERR_OUT_OF_RANGE);
  EXPECT_EQ(get_mapped_calls, 0u);
}

// Verifies that CopyTo and CopyFrom return 0 copied bytes when a kVmoId region offset exceeds or
// equals the mapped VMO size.
TEST(RequestFidlTest, VmoIdOffsetExceedsMappedSizeTest) {
  std::vector<uint8_t> backing(100, 0x5A);
  auto get_mapped =
      [&backing](fuchsia_hardware_usb_request::VmoId) -> zx::result<usb::internal::MappedVmo> {
    return zx::ok(
        usb::internal::MappedVmo{reinterpret_cast<zx_vaddr_t>(backing.data()), backing.size()});
  };

  for (size_t offset : {backing.size(), std::numeric_limits<size_t>::max() - 10}) {
    fuchsia_hardware_usb_request::Request request;
    request.data().emplace().emplace_back().vmo_id(1).offset(offset).size(20);
    usb::FidlRequest fidl_request(std::move(request));

    std::vector<uint8_t> src(20, 0xFF);
    auto copied = fidl_request.CopyTo(0, src.data(), src.size(), get_mapped);
    ASSERT_EQ(copied.size(), 1u);
    EXPECT_EQ(copied[0], 0u);

    std::vector<uint8_t> dst(20, 0);
    auto read = fidl_request.CopyFrom(0, dst.data(), dst.size(), get_mapped);
    ASSERT_EQ(read.size(), 1u);
    EXPECT_EQ(read[0], 0u);
    for (uint8_t byte : dst) {
      EXPECT_EQ(byte, 0u);
    }
  }
}

// Verifies nested ScopedOrigin save/restore, FidlRequest constructor tagging, and take_request()
// generation reset.
TEST(RequestFidlTest, ScopedOriginGenerationTest) {
  EXPECT_EQ(usb::internal::ScopedOrigin::Current(), 0u);
  usb::FidlRequest outside;
  EXPECT_EQ(outside.origin_generation(), 0u);

  {
    usb::internal::ScopedOrigin outer(11u);
    EXPECT_EQ(usb::internal::ScopedOrigin::Current(), 11u);
    usb::FidlRequest outer_req;
    EXPECT_EQ(outer_req.origin_generation(), 11u);

    {
      usb::internal::ScopedOrigin inner(22u);
      EXPECT_EQ(usb::internal::ScopedOrigin::Current(), 22u);
      usb::FidlRequest inner_req;
      EXPECT_EQ(inner_req.origin_generation(), 22u);
      (void)inner_req.take_request();
      EXPECT_EQ(inner_req.origin_generation(), 0u);
    }

    EXPECT_EQ(usb::internal::ScopedOrigin::Current(), 11u);
    usb::FidlRequest after_inner;
    EXPECT_EQ(after_inner.origin_generation(), 11u);
  }

  EXPECT_EQ(usb::internal::ScopedOrigin::Current(), 0u);
  usb::FidlRequest after_outer;
  EXPECT_EQ(after_outer.origin_generation(), 0u);
}

TEST(RequestFidlTest, SharedContextInlineSlotAndOwnershipDedup) {
  usb::FidlRequest fidl_request(usb::EndpointType::BULK);

  // Empty shared_ptr (no control block) must be ignored.
  fidl_request.add_shared_context(std::shared_ptr<void>{});

  // Null-aliased shared_ptr owns owner1's control block despite get() == nullptr.
  auto owner1 = std::make_shared<int>(1);
  auto owner2 = std::make_shared<int>(2);
  std::shared_ptr<void> null_aliased(owner1, nullptr);
  ASSERT_EQ(null_aliased.get(), nullptr);
  ASSERT_EQ(owner1.use_count(), 2);

  // Adding null_aliased occupies the primary inline slot; immediately adding owner2 must spill
  // into extra_shared_contexts_ rather than overwriting the null-aliased primary slot.
  fidl_request.add_shared_context(null_aliased);
  EXPECT_EQ(owner1.use_count(), 3);

  fidl_request.add_shared_context(owner2);
  EXPECT_EQ(owner1.use_count(), 3);
  EXPECT_EQ(owner2.use_count(), 2);

  // Adding another handle sharing owner1's or owner2's control block must deduplicate.
  fidl_request.add_shared_context(owner1);
  fidl_request.add_shared_context(owner2);
  EXPECT_EQ(owner1.use_count(), 3);
  EXPECT_EQ(owner2.use_count(), 2);

  // Move construction must preserve both primary and overflow slots.
  usb::FidlRequest moved_request(std::move(fidl_request));
  EXPECT_EQ(owner1.use_count(), 3);
  EXPECT_EQ(owner2.use_count(), 2);

  // take_request() must release all retained contexts and allow clean reuse.
  auto raw = moved_request.take_request();
  EXPECT_EQ(owner1.use_count(), 2);
  EXPECT_EQ(owner2.use_count(), 1);

  *moved_request.operator->() = std::move(raw);
  moved_request.add_shared_context(owner2);
  EXPECT_EQ(owner2.use_count(), 2);
}

TEST(RequestFidlTest, SharedVmoContextInlineMappingLookupAndClear) {
  std::vector<uint8_t> buf_a(32, 0xAA);
  std::vector<uint8_t> buf_b(32, 0xBB);
  std::vector<uint8_t> buf_fallback(32, 0xCC);
  auto owner_a = std::make_shared<int>(1);
  auto owner_b = std::make_shared<int>(2);

  usb::FidlRequest req(usb::EndpointType::BULK);
  req.add_vmo_id(1, 32, 0);
  req.add_shared_vmo_context(
      1, owner_a, usb::MappedVmo{reinterpret_cast<zx_vaddr_t>(buf_a.data()), buf_a.size()});
  EXPECT_EQ(owner_a.use_count(), 2);

  size_t fallback_calls = 0;
  auto get_mapped = [&](fuchsia_hardware_usb_request::VmoId) -> zx::result<usb::MappedVmo> {
    ++fallback_calls;
    return zx::ok(
        usb::MappedVmo{reinterpret_cast<zx_vaddr_t>(buf_fallback.data()), buf_fallback.size()});
  };

  // Primary inline slot resolves vmo_id 1 without invoking get_mapped.
  uint8_t out[32] = {};
  auto copied = req.CopyFrom(0, out, sizeof(out), get_mapped);
  ASSERT_EQ(copied.size(), 1u);
  EXPECT_EQ(copied[0], 32u);
  EXPECT_EQ(out[0], 0xAA);
  EXPECT_EQ(fallback_calls, 0u);

  // Overwriting vmo_id 1 with a new context replaces the cached mapping in overflow while retaining
  // both owners.
  req.add_shared_vmo_context(
      1, owner_b, usb::MappedVmo{reinterpret_cast<zx_vaddr_t>(buf_b.data()), buf_b.size()});
  EXPECT_EQ(owner_a.use_count(), 2);
  EXPECT_EQ(owner_b.use_count(), 2);
  copied = req.CopyFrom(0, out, sizeof(out), get_mapped);
  ASSERT_EQ(copied.size(), 1u);
  EXPECT_EQ(out[0], 0xBB);
  EXPECT_EQ(fallback_calls, 0u);

  // Clearing an overflow mapping via mapped.addr == 0 keeps owners retained and falls back to
  // get_mapped.
  req.add_shared_vmo_context(1, owner_b, usb::MappedVmo{0, 0});
  EXPECT_EQ(owner_a.use_count(), 2);
  EXPECT_EQ(owner_b.use_count(), 2);
  copied = req.CopyFrom(0, out, sizeof(out), get_mapped);
  ASSERT_EQ(copied.size(), 1u);
  EXPECT_EQ(out[0], 0xCC);
  EXPECT_EQ(fallback_calls, 1u);

  // Re-populate vmo_id 1 before verifying take_request() drops both owners and cached mappings.
  req.add_shared_vmo_context(
      1, owner_a, usb::MappedVmo{reinterpret_cast<zx_vaddr_t>(buf_a.data()), buf_a.size()});
  copied = req.CopyFrom(0, out, sizeof(out), get_mapped);
  ASSERT_EQ(copied.size(), 1u);
  EXPECT_EQ(out[0], 0xAA);
  EXPECT_EQ(fallback_calls, 1u);

  auto raw = req.take_request();
  EXPECT_EQ(owner_a.use_count(), 1);
  EXPECT_EQ(owner_b.use_count(), 1);

  *req.operator->() = std::move(raw);
  copied = req.CopyFrom(0, out, sizeof(out), get_mapped);
  ASSERT_EQ(copied.size(), 1u);
  EXPECT_EQ(out[0], 0xCC);
  EXPECT_EQ(fallback_calls, 2u);
}

TEST(RequestFidlTest, SharedVmoContextDistinctVmoIdsSameControlBlockAndEmptyCtxOrdering) {
  std::vector<uint8_t> buf1(16, 0x11);
  std::vector<uint8_t> buf2(16, 0x22);
  std::vector<uint8_t> buf3(16, 0x33);
  std::vector<uint8_t> buf_fallback(16, 0xEE);
  auto owner = std::make_shared<int>(42);
  std::shared_ptr<void> aliased_owner(owner, &buf2);

  size_t fallback_calls = 0;
  auto get_mapped = [&](fuchsia_hardware_usb_request::VmoId) -> zx::result<usb::MappedVmo> {
    ++fallback_calls;
    return zx::ok(
        usb::MappedVmo{reinterpret_cast<zx_vaddr_t>(buf_fallback.data()), buf_fallback.size()});
  };

  // Empty-context mapping occupies primary; owned VMO 2 spills to overflow. Subsequent
  // add_shared_context(owner) must see the overflow slot and avoid duplicating the refcount.
  usb::FidlRequest req(usb::EndpointType::BULK);
  req.add_vmo_id(1, 16, 0);
  req.add_vmo_id(2, 16, 0);
  req.add_vmo_id(3, 16, 0);
  req.add_shared_vmo_context(1, std::shared_ptr<void>{},
                             usb::MappedVmo{reinterpret_cast<zx_vaddr_t>(buf1.data()), 16});
  req.add_shared_vmo_context(2, owner,
                             usb::MappedVmo{reinterpret_cast<zx_vaddr_t>(buf2.data()), 16});
  EXPECT_EQ(owner.use_count(), 3);  // owner + aliased_owner + overflow slot

  req.add_shared_context(owner);
  EXPECT_EQ(owner.use_count(), 3);

  // Adding a third VMO ID sharing the same control block must preserve VMO 2's cached mapping
  // without retaining a duplicate control block reference.
  req.add_shared_vmo_context(3, aliased_owner,
                             usb::MappedVmo{reinterpret_cast<zx_vaddr_t>(buf3.data()), 16});
  EXPECT_EQ(owner.use_count(), 3);

  std::vector<uint8_t> out(48, 0);
  auto copied = req.CopyFrom(0, out.data(), out.size(), get_mapped);
  ASSERT_EQ(copied.size(), 3u);
  EXPECT_EQ(copied[0], 16u);
  EXPECT_EQ(copied[1], 16u);
  EXPECT_EQ(copied[2], 16u);
  EXPECT_EQ(out[0], 0x11);
  EXPECT_EQ(out[16], 0x22);
  EXPECT_EQ(out[32], 0x33);
  EXPECT_EQ(fallback_calls, 0u);

  // Clearing VMO 1 leaves primary empty; re-registering VMO 1 with owner must deduplicate against
  // the overflow slot without duplicating owner's refcount, and VMO 3 (which held no ctx in
  // overflow) can be cleared cleanly.
  req.add_shared_vmo_context(1, std::shared_ptr<void>{}, usb::MappedVmo{0, 0});
  req.add_shared_vmo_context(3, std::shared_ptr<void>{}, usb::MappedVmo{0, 0});
  EXPECT_EQ(owner.use_count(), 3);

  req.add_shared_vmo_context(1, owner,
                             usb::MappedVmo{reinterpret_cast<zx_vaddr_t>(buf1.data()), 16});
  EXPECT_EQ(owner.use_count(), 3);

  copied = req.CopyFrom(0, out.data(), out.size(), get_mapped);
  ASSERT_EQ(copied.size(), 3u);
  EXPECT_EQ(out[0], 0x11);
  EXPECT_EQ(out[16], 0x22);
  EXPECT_EQ(out[32], 0xEE);
  EXPECT_EQ(fallback_calls, 1u);
}

}  // namespace
