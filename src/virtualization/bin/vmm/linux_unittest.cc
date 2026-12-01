// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/virtualization/bin/vmm/linux.h"

#include <lib/fdio/fd.h>
#include <lib/zx/vmo.h>

#include <cstddef>
#include <cstdint>
#include <cstring>
#include <limits>
#include <vector>

#include <fbl/unique_fd.h>
#include <gtest/gtest.h>

#include "src/virtualization/bin/vmm/phys_mem_fake.h"

namespace {

constexpr uintptr_t kKernelOffset = 0x1000;
constexpr uintptr_t kDtbOverlayOffset = 0x3000;
constexpr size_t kGuestMemorySize = 0x4000;

// The header of an arm64 kernel image. See
// https://www.kernel.org/doc/Documentation/arm64/booting.txt.
struct Arm64ImageHeader {
  uint32_t code0;
  uint32_t code1;
  uint64_t text_offset;
  uint64_t image_size;
  uint64_t flags;
  uint64_t res2;
  uint64_t res3;
  uint64_t res4;
  uint32_t magic;
  uint32_t res5;
};
static_assert(sizeof(Arm64ImageHeader) == 64);

constexpr uint32_t kArm64ImageMagic = 0x644d5241;  // "ARM\x64"

// Offsets of fields of the x86 boot protocol's setup header. See
// https://www.kernel.org/doc/Documentation/x86/boot.txt.
constexpr size_t kBootFlagOffset = 0x1fe;
constexpr size_t kHeaderOffset = 0x202;
constexpr size_t kVersionOffset = 0x206;
constexpr size_t kInitSizeOffset = 0x260;

// Returns a file descriptor for a file holding `contents`.
fbl::unique_fd FileFd(const std::vector<std::byte>& contents) {
  zx::vmo vmo;
  if (zx::vmo::create(contents.size(), 0, &vmo) != ZX_OK ||
      vmo.write(contents.data(), 0, contents.size()) != ZX_OK) {
    return {};
  }
  fbl::unique_fd fd;
  if (fdio_fd_create(vmo.release(), fd.reset_and_get_address()) != ZX_OK) {
    return {};
  }
  return fd;
}

// Returns a file descriptor for an arm64 kernel image of `file_size` bytes,
// whose header reports an effective image size of `image_size` bytes.
fbl::unique_fd Arm64KernelFd(size_t file_size, uint64_t image_size) {
  std::vector<std::byte> image(file_size);
  const Arm64ImageHeader header = {.image_size = image_size, .magic = kArm64ImageMagic};
  memcpy(image.data(), &header, sizeof(header));
  return FileFd(image);
}

// Returns a file descriptor for an x86 kernel image whose setup header reports
// needing `init_size` bytes of memory for initialization.
fbl::unique_fd X86KernelFd(uint32_t init_size) {
  std::vector<std::byte> image(kInitSizeOffset + sizeof(init_size));
  const uint16_t boot_flag = 0xaa55;
  const uint32_t header = 0x53726448;  // "HdrS"
  const uint16_t version = 0x210;
  memcpy(&image[kBootFlagOffset], &boot_flag, sizeof(boot_flag));
  memcpy(&image[kHeaderOffset], &header, sizeof(header));
  memcpy(&image[kVersionOffset], &version, sizeof(version));
  memcpy(&image[kInitSizeOffset], &init_size, sizeof(init_size));
  return FileFd(image);
}

// Loads the kernel image read from `fd` into fresh guest physical memory of
// `memory_size` bytes at `kernel_off`, with the DTB overlay at
// `dtb_overlay_off`.
zx_status_t LoadKernel(fbl::unique_fd fd, size_t memory_size = kGuestMemorySize,
                       uintptr_t kernel_off = kKernelOffset,
                       uintptr_t dtb_overlay_off = kDtbOverlayOffset) {
  EXPECT_TRUE(fd);
  std::vector<std::byte> memory(memory_size);
  PhysMemFake phys_mem(reinterpret_cast<uintptr_t>(memory.data()), memory.size());
  return load_kernel(std::move(fd), phys_mem, kernel_off, dtb_overlay_off);
}

TEST(LinuxTest, LoadKernelLoadsKernelBeforeDtbOverlay) {
  EXPECT_EQ(LoadKernel(Arm64KernelFd(sizeof(Arm64ImageHeader), kDtbOverlayOffset - kKernelOffset)),
            ZX_OK);
  EXPECT_EQ(LoadKernel(X86KernelFd(kDtbOverlayOffset - kKernelOffset)), ZX_OK);
}

TEST(LinuxTest, LoadKernelRejectsKernelIncludingDtbOverlay) {
  // The memory that the kernel reports needing includes the DTB overlay.
  EXPECT_EQ(
      LoadKernel(Arm64KernelFd(sizeof(Arm64ImageHeader), kDtbOverlayOffset - kKernelOffset + 1)),
      ZX_ERR_OUT_OF_RANGE);
  EXPECT_EQ(LoadKernel(X86KernelFd(kDtbOverlayOffset - kKernelOffset + 1)), ZX_ERR_OUT_OF_RANGE);

  // The image itself includes the DTB overlay, though its header reports
  // needing less memory.
  EXPECT_EQ(LoadKernel(
                Arm64KernelFd(kDtbOverlayOffset - kKernelOffset + 1, sizeof(Arm64ImageHeader) + 1)),
            ZX_ERR_OUT_OF_RANGE);
}

TEST(LinuxTest, LoadKernelRejectsKernelBeyondGuestMemory) {
  // With the DTB overlay beyond guest physical memory, only the memory's end
  // limits the kernel.
  constexpr uintptr_t kDtbOverlayBeyondMemory = 2 * kGuestMemorySize;
  EXPECT_EQ(LoadKernel(Arm64KernelFd(sizeof(Arm64ImageHeader), kGuestMemorySize - kKernelOffset),
                       kGuestMemorySize, kKernelOffset, kDtbOverlayBeyondMemory),
            ZX_OK);
  EXPECT_EQ(
      LoadKernel(Arm64KernelFd(sizeof(Arm64ImageHeader), kGuestMemorySize - kKernelOffset + 1),
                 kGuestMemorySize, kKernelOffset, kDtbOverlayBeyondMemory),
      ZX_ERR_OUT_OF_RANGE);

  // The kernel's end wraps around.
  EXPECT_EQ(
      LoadKernel(Arm64KernelFd(sizeof(Arm64ImageHeader), std::numeric_limits<uint64_t>::max())),
      ZX_ERR_OUT_OF_RANGE);
}

TEST(LinuxTest, LoadKernelRejectsHeadersBeyondGuestMemory) {
  // The image fits in guest physical memory, but the x86 setup header, which
  // is read from beyond such a short image, does not.
  EXPECT_EQ(LoadKernel(FileFd(std::vector<std::byte>(sizeof(Arm64ImageHeader))), kGuestMemorySize,
                       kGuestMemorySize - sizeof(Arm64ImageHeader)),
            ZX_ERR_OUT_OF_RANGE);
}

TEST(LinuxTest, LoadKernelRejectsOffsetBeyondGuestMemory) {
  EXPECT_EQ(LoadKernel(Arm64KernelFd(sizeof(Arm64ImageHeader), sizeof(Arm64ImageHeader) + 1),
                       kGuestMemorySize, kGuestMemorySize + kKernelOffset),
            ZX_ERR_NO_RESOURCES);
}

}  // namespace
