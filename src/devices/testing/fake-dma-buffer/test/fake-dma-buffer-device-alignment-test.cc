// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/dma-buffer/buffer.h>
#include <lib/zx/bti.h>
#include <zircon/syscalls.h>

#include <cstddef>
#include <cstdint>
#include <cstring>
#include <memory>

#include <fake-dma-buffer/fake-dma-buffer.h>
#include <zxtest/zxtest.h>

namespace ddk_fake_test {
namespace {

#if defined(__aarch64__)

constexpr zx_handle_t kFakeBtiHandle = 42;
constexpr uint32_t kAlignmentLog2 = 12;

// Exercises the unaligned 128-bit SIMD load/store instructions LLVM can emit
// when vectorizing adjacent non-volatile 32-bit accesses to uncached DMA
// structs.
void Unaligned128BitLoad(const void* base) {
  asm volatile("ldur q0, [%0, #4]" : : "r"(base) : "v0", "memory");
}

void Unaligned128BitStore(void* base) {
  asm volatile(
      "movi v0.16b, #0\n"
      "stur q0, [%0, #4]\n"
      :
      : "r"(base)
      : "v0", "memory");
}

void AssertUncachedDeviceAlignmentFaults(void* base) {
  // Confirm the page is mapped and writable with an aligned 32-bit access at
  // offset +4 before asserting that unaligned 128-bit accesses trap.
  constexpr uint32_t kSentinel = 0x12345678u;
  auto* word = reinterpret_cast<volatile uint32_t*>(static_cast<uint8_t*>(base) + 4);
  *word = kSentinel;
  ASSERT_EQ(*word, kSentinel);

  ASSERT_DEATH([base] { Unaligned128BitLoad(base); });
  ASSERT_DEATH([base] { Unaligned128BitStore(base); });
  EXPECT_EQ(*word, kSentinel);
}

void AssertCachedAllowsUnaligned128BitAccess(void* base) {
  auto* bytes = static_cast<uint8_t*>(base);
  std::memset(bytes + 3, 0xaa, 18);
  ASSERT_NO_DEATH([base] {
    Unaligned128BitLoad(base);
    Unaligned128BitStore(base);
  });
  EXPECT_EQ(bytes[3], 0xaa);
  for (size_t offset = 4; offset < 20; ++offset) {
    EXPECT_EQ(bytes[offset], 0x00);
  }
  EXPECT_EQ(bytes[20], 0xaa);
}

TEST(FakeDmaBufferDeviceAlignment, UncachedContiguousBufferFaults) {
  const zx::unowned_bti kFakeBti(kFakeBtiHandle);
  auto factory = ddk_fake::CreateBufferFactory();
  std::unique_ptr<dma_buffer::ContiguousBuffer> buffer;
  ASSERT_OK(factory->CreateContiguous(*kFakeBti, zx_system_get_page_size(), kAlignmentLog2,
                                      dma_buffer::CacheOptions::kDisabled, &buffer));
  ASSERT_NO_FATAL_FAILURE(AssertUncachedDeviceAlignmentFaults(buffer->virt()));
}

TEST(FakeDmaBufferDeviceAlignment, UncachedPagedBufferFaults) {
  const zx::unowned_bti kFakeBti(kFakeBtiHandle);
  auto factory = ddk_fake::CreateBufferFactory();
  std::unique_ptr<dma_buffer::PagedBuffer> buffer;
  constexpr size_t kPageCount = 4;
  ASSERT_OK(factory->CreatePaged(*kFakeBti, zx_system_get_page_size() * kPageCount,
                                 dma_buffer::CacheOptions::kDisabled, &buffer));
  for (size_t i = 0; i < kPageCount; i++) {
    uint8_t* page_virt = static_cast<uint8_t*>(buffer->virt()) + (i * zx_system_get_page_size());
    ASSERT_NO_FATAL_FAILURE(AssertUncachedDeviceAlignmentFaults(page_virt));
  }
}

TEST(FakeDmaBufferDeviceAlignment, CachedBuffersAllowUnalignedAccess) {
  const zx::unowned_bti kFakeBti(kFakeBtiHandle);
  auto factory = ddk_fake::CreateBufferFactory();

  std::unique_ptr<dma_buffer::ContiguousBuffer> contiguous;
  ASSERT_OK(factory->CreateContiguous(*kFakeBti, zx_system_get_page_size(), kAlignmentLog2,
                                      dma_buffer::CacheOptions::kEnabled, &contiguous));
  ASSERT_NO_FATAL_FAILURE(AssertCachedAllowsUnaligned128BitAccess(contiguous->virt()));

  std::unique_ptr<dma_buffer::PagedBuffer> paged;
  constexpr size_t kPageCount = 4;
  ASSERT_OK(factory->CreatePaged(*kFakeBti, zx_system_get_page_size() * kPageCount,
                                 dma_buffer::CacheOptions::kEnabled, &paged));
  for (size_t i = 0; i < kPageCount; i++) {
    uint8_t* page_virt = static_cast<uint8_t*>(paged->virt()) + (i * zx_system_get_page_size());
    ASSERT_NO_FATAL_FAILURE(AssertCachedAllowsUnaligned128BitAccess(page_virt));
  }
}

#else

TEST(FakeDmaBufferDeviceAlignment, SkippedOnNonArm64) {
  ZXTEST_SKIP("ARM64 Device-nGnRE alignment enforcement is architecture-specific.");
}

#endif

}  // namespace
}  // namespace ddk_fake_test
