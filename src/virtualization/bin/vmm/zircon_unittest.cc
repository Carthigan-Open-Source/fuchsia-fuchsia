// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/virtualization/bin/vmm/zircon.h"

#include <lib/fdio/fd.h>
#include <lib/zbi-format/zbi.h>
#include <lib/zbitl/checking.h>
#include <lib/zbitl/item.h>
#include <lib/zbitl/items/kernel.h>
#include <lib/zx/vmo.h>

#include <cstddef>
#include <cstdint>
#include <limits>
#include <vector>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>

#include "src/virtualization/bin/vmm/phys_mem_fake.h"

namespace {

constexpr uintptr_t kKernelZbiOffset = 0x1000;
constexpr uintptr_t kDataZbiOffset = 0x2000;
constexpr size_t kGuestMemorySize = 0x3000;

struct UnifiedZbi {
  zbitl::KernelImage kernel;
  zbi_header_t data;
};

// Returns the headers of a ZBI of `zbi_size` bytes that begins with a kernel
// item reserving `reserve_memory_size` bytes beyond its image.
zbitl::KernelImage KernelZbiHeaders(uint32_t zbi_size, uint64_t reserve_memory_size) {
  return {
      .hdr_file = zbitl::ContainerHeader(zbi_size - uint32_t{sizeof(zbi_header_t)}),
      .hdr_kernel =
          zbitl::SanitizeHeader({.type = zbitl::kKernelType, .length = sizeof(zbi_kernel_t)}),
      .data_kernel = {.reserve_memory_size = reserve_memory_size},
  };
}

// Returns a file descriptor for a file holding `contents`.
template <typename T>
fbl::unique_fd FileFd(const T& contents) {
  zx::vmo vmo;
  if (zx::vmo::create(sizeof(contents), 0, &vmo) != ZX_OK ||
      vmo.write(&contents, 0, sizeof(contents)) != ZX_OK) {
    return {};
  }
  fbl::unique_fd fd;
  if (fdio_fd_create(vmo.release(), fd.reset_and_get_address()) != ZX_OK) {
    return {};
  }
  return fd;
}

// Returns a file descriptor for a unified ZBI whose kernel reserves
// `reserve_memory_size` bytes beyond its image, followed by an item with the
// header `data`, which by default is an empty, valid item.
fbl::unique_fd UnifiedZbiFd(uint64_t reserve_memory_size,
                            zbi_header_t data = zbitl::SanitizeHeader({.type = ZBI_TYPE_CMDLINE})) {
  return FileFd(UnifiedZbi{
      .kernel = KernelZbiHeaders(sizeof(UnifiedZbi), reserve_memory_size),
      .data = data,
  });
}

TEST(ZirconTest, ReadUnifiedZbiRejectsWrappingReservation) {
  std::vector<std::byte> memory(kGuestMemorySize);
  PhysMemFake phys_mem(reinterpret_cast<uintptr_t>(memory.data()), memory.size());
  uintptr_t guest_ip;

  // The reserved size wraps around.
  fbl::unique_fd fd = UnifiedZbiFd(std::numeric_limits<uint64_t>::max());
  ASSERT_TRUE(fd);
  EXPECT_EQ(read_unified_zbi(std::move(fd), kKernelZbiOffset, kDataZbiOffset, phys_mem, &guest_ip),
            ZX_ERR_OUT_OF_RANGE);

  // The reservation's end wraps around to zero.
  fd = UnifiedZbiFd(uint64_t{0} - kKernelZbiOffset - sizeof(zbitl::KernelImage));
  ASSERT_TRUE(fd);
  EXPECT_EQ(read_unified_zbi(std::move(fd), kKernelZbiOffset, kDataZbiOffset, phys_mem, &guest_ip),
            ZX_ERR_OUT_OF_RANGE);
}

TEST(ZirconTest, ReadUnifiedZbiRejectsReservationBeyondGuestMemory) {
  std::vector<std::byte> memory(kGuestMemorySize);
  PhysMemFake phys_mem(reinterpret_cast<uintptr_t>(memory.data()), memory.size());
  uintptr_t guest_ip;

  fbl::unique_fd fd = UnifiedZbiFd(kGuestMemorySize);
  ASSERT_TRUE(fd);
  EXPECT_EQ(read_unified_zbi(std::move(fd), kKernelZbiOffset, kDataZbiOffset, phys_mem, &guest_ip),
            ZX_ERR_OUT_OF_RANGE);
}

TEST(ZirconTest, ReadUnifiedZbiRejectsReservationIncludingDataZbi) {
  std::vector<std::byte> memory(kGuestMemorySize);
  PhysMemFake phys_mem(reinterpret_cast<uintptr_t>(memory.data()), memory.size());
  uintptr_t guest_ip;

  // The reservation ends just past the data ZBI's offset.
  fbl::unique_fd fd =
      UnifiedZbiFd(kDataZbiOffset - kKernelZbiOffset - sizeof(zbitl::KernelImage) + 1);
  ASSERT_TRUE(fd);
  EXPECT_EQ(read_unified_zbi(std::move(fd), kKernelZbiOffset, kDataZbiOffset, phys_mem, &guest_ip),
            ZX_ERR_OUT_OF_RANGE);
}

TEST(ZirconTest, ReadUnifiedZbiLoadsZbi) {
  std::vector<std::byte> memory(kGuestMemorySize);
  PhysMemFake phys_mem(reinterpret_cast<uintptr_t>(memory.data()), memory.size());
  uintptr_t guest_ip;

  // The reservation ends at the data ZBI's offset.
  fbl::unique_fd fd = UnifiedZbiFd(kDataZbiOffset - kKernelZbiOffset - sizeof(zbitl::KernelImage));
  ASSERT_TRUE(fd);
  ASSERT_EQ(read_unified_zbi(std::move(fd), kKernelZbiOffset, kDataZbiOffset, phys_mem, &guest_ip),
            ZX_OK);

  // The kernel ZBI holds the kernel item, and the data ZBI the data item.
  zbi_header_t kernel_zbi_header = phys_mem.read<zbi_header_t>(kKernelZbiOffset);
  EXPECT_EQ(kernel_zbi_header.type, ZBI_TYPE_CONTAINER);
  EXPECT_EQ(kernel_zbi_header.length, sizeof(zbitl::KernelImage) - sizeof(zbi_header_t));
  zbi_header_t data_zbi_header = phys_mem.read<zbi_header_t>(kDataZbiOffset);
  EXPECT_EQ(data_zbi_header.type, ZBI_TYPE_CONTAINER);
  EXPECT_EQ(data_zbi_header.length, sizeof(zbi_header_t));
  zbi_header_t data_item_header =
      phys_mem.read<zbi_header_t>(kDataZbiOffset + sizeof(zbi_header_t));
  EXPECT_EQ(data_item_header.type, ZBI_TYPE_CMDLINE);
}

TEST(ZirconTest, ReadUnifiedZbiLoadsZbiWithoutDataItems) {
  std::vector<std::byte> memory(kGuestMemorySize);
  PhysMemFake phys_mem(reinterpret_cast<uintptr_t>(memory.data()), memory.size());
  uintptr_t guest_ip;

  fbl::unique_fd fd = FileFd(KernelZbiHeaders(sizeof(zbitl::KernelImage), 0));
  ASSERT_TRUE(fd);
  ASSERT_EQ(read_unified_zbi(std::move(fd), kKernelZbiOffset, kDataZbiOffset, phys_mem, &guest_ip),
            ZX_OK);

  // The data ZBI is an empty container.
  zbi_header_t data_zbi_header = phys_mem.read<zbi_header_t>(kDataZbiOffset);
  EXPECT_EQ(data_zbi_header.type, ZBI_TYPE_CONTAINER);
  EXPECT_EQ(data_zbi_header.length, 0u);
}

TEST(ZirconTest, ReadUnifiedZbiRejectsInvalidItemAfterKernel) {
  std::vector<std::byte> memory(kGuestMemorySize);
  PhysMemFake phys_mem(reinterpret_cast<uintptr_t>(memory.data()), memory.size());
  uintptr_t guest_ip;

  // Unsanitized, the data item's header lacks the item magic number.
  fbl::unique_fd fd = UnifiedZbiFd(0, {.type = ZBI_TYPE_CMDLINE});
  ASSERT_TRUE(fd);
  EXPECT_EQ(read_unified_zbi(std::move(fd), kKernelZbiOffset, kDataZbiOffset, phys_mem, &guest_ip),
            ZX_ERR_INTERNAL);
}

TEST(ZirconTest, ReadUnifiedZbiRejectsZbiBeyondGuestMemory) {
  std::vector<std::byte> memory(kGuestMemorySize);
  uintptr_t guest_ip;

  // Guest memory ends within the kernel ZBI's headers, then within the data
  // ZBI.
  for (size_t memory_size :
       {kKernelZbiOffset + sizeof(zbi_header_t), kDataZbiOffset + sizeof(zbi_header_t)}) {
    PhysMemFake phys_mem(reinterpret_cast<uintptr_t>(memory.data()), memory_size);
    fbl::unique_fd fd = UnifiedZbiFd(0);
    ASSERT_TRUE(fd);
    EXPECT_EQ(
        read_unified_zbi(std::move(fd), kKernelZbiOffset, kDataZbiOffset, phys_mem, &guest_ip),
        ZX_ERR_OUT_OF_RANGE)
        << "guest memory size: " << memory_size;
  }
}

}  // namespace
