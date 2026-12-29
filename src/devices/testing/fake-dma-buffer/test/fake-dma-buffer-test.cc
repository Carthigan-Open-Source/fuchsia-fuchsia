// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/dma-buffer/buffer.h>
#include <lib/driver/mmio/cpp/mmio.h>
#include <zircon/syscalls/object.h>
#include <zircon/types.h>

#include <cstdint>

#include <fake-dma-buffer/fake-dma-buffer.h>
#include <fbl/algorithm.h>
#include <zxtest/zxtest.h>

namespace ddk_fake_test {
namespace {

void AssertVmoCachePolicy(const zx::vmo& vmo, uint32_t expected_policy) {
  zx_info_vmo_t info = {};
  ASSERT_OK(vmo.get_info(ZX_INFO_VMO, &info, sizeof(info), nullptr, nullptr));
  EXPECT_EQ(info.cache_policy, expected_policy);
}

void AssertAlignedWordAccess(void* base) {
  constexpr uint32_t kSentinel = 0x12345678u;
  auto* word = reinterpret_cast<volatile uint32_t*>(static_cast<uint8_t*>(base) + 4);
  *word = kSentinel;
  EXPECT_EQ(*word, kSentinel);
}

}  // namespace

constexpr zx_handle_t kFakeBtiHandle = 42;
constexpr auto kAlignmentLog2 = 12;

TEST(FakeDmaBuffer, ContiguousBufferMultiPage) {
  auto factory = ddk_fake::CreateBufferFactory();
  std::unique_ptr<dma_buffer::ContiguousBuffer> buffer;
  ASSERT_EQ(factory->CreateContiguous(*zx::unowned_bti(kFakeBtiHandle),
                                      static_cast<size_t>(zx_system_get_page_size()) * 2, 0,
                                      dma_buffer::CacheOptions::kEnabled, &buffer),
            ZX_ERR_NOT_SUPPORTED);
}

TEST(FakeDmaBuffer, ContiguousBuffer) {
  auto factory = ddk_fake::CreateBufferFactory();
  std::unique_ptr<dma_buffer::ContiguousBuffer> buffer;
  ASSERT_OK(factory->CreateContiguous(*zx::unowned_bti(kFakeBtiHandle), zx_system_get_page_size(),
                                      kAlignmentLog2, dma_buffer::CacheOptions::kEnabled, &buffer));
  ASSERT_EQ(ddk_fake::PhysToVirt(buffer->phys()), buffer->virt());
  auto& page = ddk_fake::GetPage(buffer->phys());
  ASSERT_EQ(page.alignment_log2, kAlignmentLog2);
  ASSERT_EQ(page.bti, kFakeBtiHandle);
  ASSERT_TRUE(page.contiguous);
  ASSERT_TRUE(page.enable_cache);
  ASSERT_EQ(page.size, zx_system_get_page_size());
  ASSERT_NO_FATAL_FAILURE(AssertVmoCachePolicy(page.backing_storage, ZX_CACHE_POLICY_CACHED));
  AssertAlignedWordAccess(buffer->virt());
}

TEST(FakeDmaBuffer, UncachedContiguousBuffer) {
  auto factory = ddk_fake::CreateBufferFactory();
  std::unique_ptr<dma_buffer::ContiguousBuffer> buffer;
  ASSERT_OK(factory->CreateContiguous(*zx::unowned_bti(kFakeBtiHandle), zx_system_get_page_size(),
                                      kAlignmentLog2, dma_buffer::CacheOptions::kDisabled,
                                      &buffer));
  ASSERT_EQ(ddk_fake::PhysToVirt(buffer->phys()), buffer->virt());
  auto& page = ddk_fake::GetPage(buffer->phys());
  ASSERT_EQ(page.alignment_log2, kAlignmentLog2);
  ASSERT_EQ(page.bti, kFakeBtiHandle);
  ASSERT_TRUE(page.contiguous);
  ASSERT_FALSE(page.enable_cache);
  ASSERT_EQ(page.size, zx_system_get_page_size());
  ASSERT_NO_FATAL_FAILURE(
      AssertVmoCachePolicy(page.backing_storage, ZX_CACHE_POLICY_UNCACHED_DEVICE));
  AssertAlignedWordAccess(buffer->virt());
}

TEST(FakeDmaBuffer, UncachedPagedBuffer) {
  auto factory = ddk_fake::CreateBufferFactory();
  std::unique_ptr<dma_buffer::PagedBuffer> buffer;
  constexpr auto kPageCount = 4;
  ASSERT_OK(factory->CreatePaged(*zx::unowned_bti(kFakeBtiHandle),
                                 static_cast<size_t>(zx_system_get_page_size()) * kPageCount,
                                 dma_buffer::CacheOptions::kDisabled, &buffer));
  for (size_t i = 0; i < kPageCount; i++) {
    uint8_t* page_virt = static_cast<uint8_t*>(buffer->virt()) + (i * zx_system_get_page_size());
    ASSERT_EQ(ddk_fake::PhysToVirt(buffer->phys()[i]), page_virt);
    auto& page = ddk_fake::GetPage(buffer->phys()[i]);
    ASSERT_EQ(page.bti, kFakeBtiHandle);
    ASSERT_FALSE(page.contiguous);
    ASSERT_FALSE(page.enable_cache);
    ASSERT_EQ(page.size, zx_system_get_page_size() * kPageCount);
    ASSERT_NO_FATAL_FAILURE(
        AssertVmoCachePolicy(page.backing_storage, ZX_CACHE_POLICY_UNCACHED_DEVICE));
    AssertAlignedWordAccess(page_virt);
  }
}

TEST(FakeDmaBuffer, CachedPagedBuffer) {
  auto factory = ddk_fake::CreateBufferFactory();
  std::unique_ptr<dma_buffer::PagedBuffer> buffer;
  constexpr auto kPageCount = 4;
  ASSERT_OK(factory->CreatePaged(*zx::unowned_bti(kFakeBtiHandle),
                                 static_cast<size_t>(zx_system_get_page_size()) * kPageCount,
                                 dma_buffer::CacheOptions::kEnabled, &buffer));
  for (size_t i = 0; i < kPageCount; i++) {
    uint8_t* page_virt = static_cast<uint8_t*>(buffer->virt()) + (i * zx_system_get_page_size());
    ASSERT_EQ(ddk_fake::PhysToVirt(buffer->phys()[i]), page_virt);
    auto& page = ddk_fake::GetPage(buffer->phys()[i]);
    ASSERT_EQ(page.bti, kFakeBtiHandle);
    ASSERT_FALSE(page.contiguous);
    ASSERT_TRUE(page.enable_cache);
    ASSERT_EQ(page.size, zx_system_get_page_size() * kPageCount);
    ASSERT_NO_FATAL_FAILURE(AssertVmoCachePolicy(page.backing_storage, ZX_CACHE_POLICY_CACHED));
    AssertAlignedWordAccess(page_virt);
  }
}

}  // namespace ddk_fake_test
