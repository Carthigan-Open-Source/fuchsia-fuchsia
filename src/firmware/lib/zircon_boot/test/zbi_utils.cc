// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/zbi-format/kernel.h>
#include <lib/zbi-format/zbi.h>
#include <lib/zbi/zbi.h>
#include <lib/zircon_boot/zbi_utils.h>

#include <cstdint>
#include <limits>
#include <vector>

#include <zxtest/zxtest.h>

namespace {

constexpr uint32_t ZbiAlign(uint32_t n) { return ((n + ZBI_ALIGNMENT - 1) & -ZBI_ALIGNMENT); }

TEST(ZbiTests, ZbiFileItemAppend) {
  constexpr char kFileName[] = "file name";
  constexpr size_t kFileNameLen = sizeof(kFileName) - 1;
  constexpr char kFileContent[] = "file content";
  struct {
    zbi_header_t header;
    zbi_header_t file_hdr;
    uint8_t file_payload[ZbiAlign(1 + kFileNameLen + sizeof(kFileContent))];
  } test_zbi;
  ASSERT_EQ(zbi_init(&test_zbi, sizeof(test_zbi)), ZBI_RESULT_OK);
  ASSERT_EQ(AppendZbiFile(&test_zbi.header, sizeof(test_zbi), kFileName, kFileContent,
                          sizeof(kFileContent)),
            ZBI_RESULT_OK);

  ASSERT_EQ(test_zbi.file_hdr.type, ZBI_TYPE_BOOTLOADER_FILE);
  ASSERT_EQ(test_zbi.file_hdr.extra, 0);
  ASSERT_EQ(test_zbi.file_hdr.length, 1 + kFileNameLen + sizeof(kFileContent));
  const uint8_t* payload = test_zbi.file_payload;
  ASSERT_EQ(payload[0], kFileNameLen);
  ASSERT_BYTES_EQ(payload + 1, kFileName, kFileNameLen);
  ASSERT_BYTES_EQ(payload + 1 + kFileNameLen, kFileContent, sizeof(kFileContent));
}

TEST(ZbiTests, NameTooLong) {
  std::string name(257, 'a');
  ASSERT_EQ(AppendZbiFile(nullptr, 0, name.data(), nullptr, 0), ZBI_RESULT_ERROR);
}

TEST(ZbiTests, AppendZbiFilePayloadLengthOverflow) {
  std::string name(10, 'a');
  size_t overflow_size = std::numeric_limits<size_t>::max() - name.size();
  ASSERT_EQ(AppendZbiFile(nullptr, 0, name.data(), nullptr, overflow_size), ZBI_RESULT_TOO_BIG);
}

constexpr size_t kKernelEntryValue = 1;
constexpr size_t kKernelReserveMemeorySizeValue = 64;

struct TestZbiKernel {
  zbi_header_t hdr_file;
  zbi_header_t hdr_kernel;
  zbi_kernel_t data_kernel;
  uint8_t kernel_payload[64];

  static constexpr size_t RequiredBufferSize() {
    return sizeof(TestZbiKernel) + kKernelReserveMemeorySizeValue;
  }
};

struct TestZirconKernelImage {
  TestZbiKernel kernel;
  zbi_header_t zbi_item;
  uint8_t zbi_item_payload[64];
};

struct RelocateToTailExpectedLayout {
  TestZirconKernelImage image;
  TestZbiKernel relocated __attribute__((__aligned__(ZIRCON_BOOT_KERNEL_ALIGN)));

  static constexpr size_t RequiredZbiCapacity() {
    return offsetof(RelocateToTailExpectedLayout, relocated) + sizeof(TestZbiKernel) +
           kKernelReserveMemeorySizeValue;
  }
};

TestZirconKernelImage CreateTestZirconKernelImage() {
  TestZirconKernelImage test_kernel;
  EXPECT_EQ(zbi_init(&test_kernel, sizeof(test_kernel)), ZBI_RESULT_OK);
  void* payload;
  EXPECT_EQ(
      zbi_create_entry(
          &test_kernel, sizeof(test_kernel),
#ifdef __aarch64__
          ZBI_TYPE_KERNEL_ARM64,
#elif defined(__x86_64__) || defined(__i386__)
          ZBI_TYPE_KERNEL_X64,
#elif defined(__riscv)
          ZBI_TYPE_KERNEL_RISCV64,
#else
#error "what architecture?"
#endif
          0, 0, sizeof(test_kernel.kernel.data_kernel) + sizeof(test_kernel.kernel.kernel_payload),
          &payload),
      ZBI_RESULT_OK);
  test_kernel.kernel.data_kernel.entry = kKernelEntryValue;
  test_kernel.kernel.data_kernel.reserve_memory_size = kKernelReserveMemeorySizeValue;
  memset(test_kernel.kernel.kernel_payload, 0xaa, sizeof(test_kernel.kernel.kernel_payload));

  // Create a zbi items payload
  EXPECT_EQ(zbi_create_entry(&test_kernel, sizeof(test_kernel), ZBI_TYPE_CMDLINE, 0, 0,
                             sizeof(test_kernel.zbi_item_payload), &payload),
            ZBI_RESULT_OK);
  EXPECT_EQ(test_kernel.kernel.hdr_file.length,
            sizeof(TestZirconKernelImage) - sizeof(zbi_header_t));
  memset(test_kernel.zbi_item_payload, 0x55, sizeof(test_kernel.zbi_item_payload));
  return test_kernel;
}

TEST(ZbiTests, RelocateKernel) {
  TestZirconKernelImage test_kernel = CreateTestZirconKernelImage();
  uint8_t relocate_buffer[TestZbiKernel::RequiredBufferSize()]
      __attribute__((__aligned__(ZIRCON_BOOT_KERNEL_ALIGN)));
  size_t buffer_size = sizeof(relocate_buffer);
  ASSERT_EQ(
      static_cast<uint8_t*>(RelocateKernel(reinterpret_cast<const zbi_header_t*>(&test_kernel),
                                           relocate_buffer, &buffer_size)),
      relocate_buffer + test_kernel.kernel.data_kernel.entry);
  TestZbiKernel relocated_kernel;
  memcpy(&relocated_kernel, relocate_buffer, sizeof(relocated_kernel));
  // Relocated container header is updated to required boot size (factoring in reserved memory).
  ASSERT_EQ(relocated_kernel.hdr_file.length, sizeof(TestZbiKernel) - sizeof(zbi_header_t));
  // All other payload should remain the same except the container header.
  ASSERT_EQ(memcmp(&test_kernel.kernel.hdr_kernel, &relocated_kernel.hdr_kernel,
                   sizeof(relocated_kernel) - sizeof(zbi_header_t)),
            0);
}

TEST(ZbiTests, RelocateKernelToTail) {
  TestZirconKernelImage test_kernel = CreateTestZirconKernelImage();
  static RelocateToTailExpectedLayout actual;
  static uint8_t buffer[RelocateToTailExpectedLayout::RequiredZbiCapacity()]
      __attribute__((__aligned__(ZIRCON_BOOT_KERNEL_ALIGN)));
  memset(buffer, 0, sizeof(buffer));
  memcpy(buffer, &test_kernel, sizeof(test_kernel));

  size_t buffer_size = sizeof(buffer);
  void* entry = RelocateKernelToTail(reinterpret_cast<zbi_header_t*>(buffer), &buffer_size);
  ASSERT_EQ(entry, buffer + offsetof(RelocateToTailExpectedLayout, relocated) + kKernelEntryValue);
  memcpy(&actual, buffer, sizeof(buffer));
  // Original container remains the same.
  ASSERT_EQ(memcmp(&actual.image, &test_kernel, sizeof(test_kernel)), 0);
  // Relocated container header is updated to required boot size (factoring in reserved memory).
  ASSERT_EQ(actual.relocated.hdr_file.length, sizeof(TestZbiKernel) - sizeof(zbi_header_t));
  // All other kernel payload should remain the same except the container header.
  ASSERT_EQ(memcmp(&test_kernel.kernel.hdr_kernel, &actual.relocated.hdr_kernel,
                   sizeof(TestZbiKernel) - sizeof(zbi_header_t)),
            0);
}

TEST(ZbiTests, RelocateKernelInvalidZbiType) {
  TestZirconKernelImage test_kernel = CreateTestZirconKernelImage();
  test_kernel.kernel.hdr_file.type = ZBI_TYPE_DISCARD;
  uint8_t relocate_buffer[sizeof(TestZirconKernelImage)];
  size_t buffer_size = sizeof(relocate_buffer);
  ASSERT_EQ(RelocateKernel(reinterpret_cast<const zbi_header_t*>(&test_kernel), relocate_buffer,
                           &buffer_size),
            nullptr);
}

TEST(ZbiTests, RelocateKernelUnalignedBuffer) {
  TestZirconKernelImage test_kernel = CreateTestZirconKernelImage();
  test_kernel.kernel.hdr_file.type = ZBI_TYPE_DISCARD;
  uint8_t relocate_buffer[sizeof(TestZirconKernelImage) + 1]
      __attribute__((__aligned__(ZIRCON_BOOT_KERNEL_ALIGN)));
  size_t buffer_size = sizeof(relocate_buffer);
  ASSERT_EQ(RelocateKernel(reinterpret_cast<const zbi_header_t*>(&test_kernel), relocate_buffer + 1,
                           &buffer_size),
            nullptr);
}

TEST(ZbiTests, RelocateKernelInvalidZbiKernelType) {
  TestZirconKernelImage test_kernel = CreateTestZirconKernelImage();
  test_kernel.kernel.hdr_kernel.type = ZBI_TYPE_DISCARD;
  uint8_t relocate_buffer[sizeof(TestZirconKernelImage)]
      __attribute__((__aligned__(ZIRCON_BOOT_KERNEL_ALIGN)));
  size_t buffer_size = sizeof(relocate_buffer);
  ASSERT_EQ(RelocateKernel(reinterpret_cast<const zbi_header_t*>(&test_kernel), relocate_buffer,
                           &buffer_size),
            nullptr);
}

TEST(ZbiTests, RelocateKernelKernelTooLarge) {
  TestZirconKernelImage test_kernel = CreateTestZirconKernelImage();
  uint8_t relocate_buffer[sizeof(TestZbiKernel) + kKernelReserveMemeorySizeValue - 1]
      __attribute__((__aligned__(ZIRCON_BOOT_KERNEL_ALIGN)));
  ;
  size_t buffer_size = sizeof(relocate_buffer);
  ASSERT_EQ(RelocateKernel(reinterpret_cast<const zbi_header_t*>(&test_kernel), relocate_buffer,
                           &buffer_size),
            nullptr);
  ASSERT_EQ(buffer_size, sizeof(relocate_buffer) + 1);
}

TEST(ZbiTests, RelocateKernelToTailBufferToSmall) {
  TestZirconKernelImage test_kernel = CreateTestZirconKernelImage();
  static uint8_t buffer[RelocateToTailExpectedLayout::RequiredZbiCapacity() - 1]
      __attribute__((__aligned__(ZIRCON_BOOT_KERNEL_ALIGN)));
  memset(buffer, 0, sizeof(buffer));
  memcpy(buffer, &test_kernel, sizeof(test_kernel));
  size_t buffer_size = sizeof(buffer);
  ASSERT_EQ(RelocateKernelToTail(reinterpret_cast<zbi_header_t*>(buffer), &buffer_size), nullptr);
  ASSERT_EQ(buffer_size, sizeof(buffer) + 1);
}

TEST(ZbiTests, RelocateKernelReserveMemorySizeOverflow) {
  TestZirconKernelImage test_kernel = CreateTestZirconKernelImage();
  // Set reserve_memory_size so that kernel_len + reserve_memory_size wraps to 0.
  test_kernel.kernel.data_kernel.reserve_memory_size =
      std::numeric_limits<size_t>::max() - sizeof(TestZbiKernel) + 1;
  uint8_t relocate_buffer[sizeof(TestZbiKernel)]
      __attribute__((__aligned__(ZIRCON_BOOT_KERNEL_ALIGN)));
  size_t buffer_size = 1;
  ASSERT_EQ(RelocateKernel(reinterpret_cast<const zbi_header_t*>(&test_kernel), relocate_buffer,
                           &buffer_size),
            nullptr);
}

TEST(ZbiTests, RelocateKernelToTailReserveMemorySizeOverflow) {
  TestZirconKernelImage test_kernel = CreateTestZirconKernelImage();
  test_kernel.kernel.data_kernel.reserve_memory_size =
      std::numeric_limits<size_t>::max() - sizeof(TestZbiKernel) + 1;
  static uint8_t buffer[RelocateToTailExpectedLayout::RequiredZbiCapacity()]
      __attribute__((__aligned__(ZIRCON_BOOT_KERNEL_ALIGN)));
  memset(buffer, 0, sizeof(buffer));
  memcpy(buffer, &test_kernel, sizeof(test_kernel));
  size_t buffer_size = offsetof(RelocateToTailExpectedLayout, relocated) + 1;
  ASSERT_EQ(RelocateKernelToTail(reinterpret_cast<zbi_header_t*>(buffer), &buffer_size), nullptr);
}

constexpr uint8_t kSentinelByte = 0xcc;

void VerifyRelocatedKernel(const TestZirconKernelImage& expected, const uint8_t* zbi_start,
                           const uint8_t* relocate_start) {
  // Original container remains intact.
  ASSERT_BYTES_EQ(zbi_start, &expected, sizeof(expected));
  TestZbiKernel relocated;
  memcpy(&relocated, relocate_start, sizeof(relocated));
  // Relocated container header is updated to the kernel item length.
  ASSERT_EQ(relocated.hdr_file.length, sizeof(TestZbiKernel) - sizeof(zbi_header_t));
  // All remaining kernel bytes match the original image.
  ASSERT_BYTES_EQ(&relocated.hdr_kernel, &expected.kernel.hdr_kernel,
                  sizeof(TestZbiKernel) - sizeof(zbi_header_t));
}

void VerifyBytesFill(const uint8_t* data, size_t len, uint8_t expected) {
  for (size_t i = 0; i < len; ++i) {
    ASSERT_EQ(data[i], expected, "byte mismatch at offset %zu", i);
  }
}

TEST(ZbiTests, RelocateKernelToTailCapacitySmallerThanRelocateOffset) {
  TestZirconKernelImage test_kernel = CreateTestZirconKernelImage();
  static uint8_t buffer[RelocateToTailExpectedLayout::RequiredZbiCapacity()]
      __attribute__((__aligned__(ZIRCON_BOOT_KERNEL_ALIGN)));
  memset(buffer, kSentinelByte, sizeof(buffer));
  memcpy(buffer, &test_kernel, sizeof(test_kernel));

  size_t capacity = sizeof(TestZirconKernelImage);
  ASSERT_EQ(RelocateKernelToTail(reinterpret_cast<zbi_header_t*>(buffer), &capacity), nullptr);
  ASSERT_EQ(capacity, RelocateToTailExpectedLayout::RequiredZbiCapacity());
  ASSERT_NO_FATAL_FAILURE(VerifyBytesFill(buffer + sizeof(test_kernel),
                                          sizeof(buffer) - sizeof(test_kernel), kSentinelByte));
}

TEST(ZbiTests, RelocateKernelToTailAddressWraparound) {
  TestZirconKernelImage test_kernel = CreateTestZirconKernelImage();
  static uint8_t buffer[RelocateToTailExpectedLayout::RequiredZbiCapacity()]
      __attribute__((__aligned__(ZIRCON_BOOT_KERNEL_ALIGN)));
  memset(buffer, kSentinelByte, sizeof(buffer));

  const size_t relocate_offset = offsetof(RelocateToTailExpectedLayout, relocated);
  const uintptr_t relocate_addr = reinterpret_cast<uintptr_t>(buffer) + relocate_offset;
  // Choose reserve_memory_size so relocate_addr + required_size wraps modulo address space to 0.
  const size_t wrap_required_size = (std::numeric_limits<uintptr_t>::max() - relocate_addr) + 1;
  ASSERT_GE(wrap_required_size, sizeof(TestZbiKernel));
  test_kernel.kernel.data_kernel.reserve_memory_size = wrap_required_size - sizeof(TestZbiKernel);
  memcpy(buffer, &test_kernel, sizeof(test_kernel));

  size_t capacity = sizeof(TestZirconKernelImage);
  ASSERT_EQ(RelocateKernelToTail(reinterpret_cast<zbi_header_t*>(buffer), &capacity), nullptr);
  ASSERT_EQ(capacity, sizeof(TestZirconKernelImage));
  ASSERT_NO_FATAL_FAILURE(VerifyBytesFill(buffer + sizeof(test_kernel),
                                          sizeof(buffer) - sizeof(test_kernel), kSentinelByte));
}

TEST(ZbiTests, RelocateKernelToTailAddressSpaceBoundary) {
  TestZirconKernelImage test_kernel = CreateTestZirconKernelImage();
  static uint8_t buffer[RelocateToTailExpectedLayout::RequiredZbiCapacity()]
      __attribute__((__aligned__(ZIRCON_BOOT_KERNEL_ALIGN)));
  memset(buffer, kSentinelByte, sizeof(buffer));

  const size_t relocate_offset = offsetof(RelocateToTailExpectedLayout, relocated);
  const uintptr_t relocate_addr = reinterpret_cast<uintptr_t>(buffer) + relocate_offset;
  // Exact non-wrapping upper bound: relocate_addr + required_size == UINTPTR_MAX.
  const size_t max_non_wrapping_size = std::numeric_limits<uintptr_t>::max() - relocate_addr;
  ASSERT_GE(max_non_wrapping_size, sizeof(TestZbiKernel));
  test_kernel.kernel.data_kernel.reserve_memory_size =
      max_non_wrapping_size - sizeof(TestZbiKernel);
  memcpy(buffer, &test_kernel, sizeof(test_kernel));

  size_t capacity = sizeof(TestZirconKernelImage);
  ASSERT_EQ(RelocateKernelToTail(reinterpret_cast<zbi_header_t*>(buffer), &capacity), nullptr);
  ASSERT_EQ(capacity, std::numeric_limits<uintptr_t>::max() - reinterpret_cast<uintptr_t>(buffer));
  ASSERT_NO_FATAL_FAILURE(VerifyBytesFill(buffer + sizeof(test_kernel),
                                          sizeof(buffer) - sizeof(test_kernel), kSentinelByte));
}

TEST(ZbiTests, RelocateKernelToTailRequiredCapacityOverflow) {
  TestZirconKernelImage test_kernel = CreateTestZirconKernelImage();
  // GetKernelLength succeeds with required_size == SIZE_MAX, but relocate_offset + required_size
  // overflows size_t.
  test_kernel.kernel.data_kernel.reserve_memory_size =
      std::numeric_limits<size_t>::max() - sizeof(TestZbiKernel);
  static uint8_t buffer[RelocateToTailExpectedLayout::RequiredZbiCapacity()]
      __attribute__((__aligned__(ZIRCON_BOOT_KERNEL_ALIGN)));

  const size_t relocate_offset = offsetof(RelocateToTailExpectedLayout, relocated);
  const size_t capacities[] = {relocate_offset + 1, relocate_offset - 1};
  for (size_t initial_capacity : capacities) {
    memset(buffer, kSentinelByte, sizeof(buffer));
    memcpy(buffer, &test_kernel, sizeof(test_kernel));
    size_t capacity = initial_capacity;
    ASSERT_EQ(RelocateKernelToTail(reinterpret_cast<zbi_header_t*>(buffer), &capacity), nullptr);
    ASSERT_EQ(capacity, initial_capacity);
    ASSERT_NO_FATAL_FAILURE(VerifyBytesFill(buffer + sizeof(test_kernel),
                                            sizeof(buffer) - sizeof(test_kernel), kSentinelByte));
  }
}

TEST(ZbiTests, RelocateKernelToTailMaxCapacity) {
  TestZirconKernelImage test_kernel = CreateTestZirconKernelImage();
  static uint8_t buffer[RelocateToTailExpectedLayout::RequiredZbiCapacity()]
      __attribute__((__aligned__(ZIRCON_BOOT_KERNEL_ALIGN)));
  memset(buffer, 0, sizeof(buffer));
  memcpy(buffer, &test_kernel, sizeof(test_kernel));

  size_t capacity = std::numeric_limits<size_t>::max();
  const size_t relocate_offset = offsetof(RelocateToTailExpectedLayout, relocated);
  void* entry = RelocateKernelToTail(reinterpret_cast<zbi_header_t*>(buffer), &capacity);
  ASSERT_EQ(entry, buffer + relocate_offset + kKernelEntryValue);
  ASSERT_EQ(capacity, std::numeric_limits<size_t>::max());
  ASSERT_NO_FATAL_FAILURE(VerifyRelocatedKernel(test_kernel, buffer, buffer + relocate_offset));
}

TEST(ZbiTests, RelocateKernelToTailAlreadyAlignedEnd) {
  TestZirconKernelImage test_kernel = CreateTestZirconKernelImage();
  static uint8_t buffer[ZIRCON_BOOT_KERNEL_ALIGN + TestZbiKernel::RequiredBufferSize()]
      __attribute__((__aligned__(ZIRCON_BOOT_KERNEL_ALIGN)));
  memset(buffer, 0, sizeof(buffer));

  // Place the ZBI so its end lands exactly on the 64 KiB boundary (align_pad == 0).
  uint8_t* zbi_start = buffer + ZIRCON_BOOT_KERNEL_ALIGN - sizeof(TestZirconKernelImage);
  uint8_t* relocate_start = buffer + ZIRCON_BOOT_KERNEL_ALIGN;
  memcpy(zbi_start, &test_kernel, sizeof(test_kernel));

  const size_t expected_capacity =
      sizeof(TestZirconKernelImage) + TestZbiKernel::RequiredBufferSize();
  size_t capacity = expected_capacity - 1;
  ASSERT_EQ(RelocateKernelToTail(reinterpret_cast<zbi_header_t*>(zbi_start), &capacity), nullptr);
  ASSERT_EQ(capacity, expected_capacity);

  void* entry = RelocateKernelToTail(reinterpret_cast<zbi_header_t*>(zbi_start), &capacity);
  ASSERT_EQ(entry, relocate_start + kKernelEntryValue);
  ASSERT_EQ(capacity, expected_capacity);
  ASSERT_NO_FATAL_FAILURE(VerifyRelocatedKernel(test_kernel, zbi_start, relocate_start));
}

TEST(ZbiTests, RelocateKernelToTailUnalignedStart) {
  TestZirconKernelImage test_kernel = CreateTestZirconKernelImage();
  static uint8_t buffer[ZIRCON_BOOT_KERNEL_ALIGN + TestZbiKernel::RequiredBufferSize()]
      __attribute__((__aligned__(ZIRCON_BOOT_KERNEL_ALIGN)));
  memset(buffer, 0, sizeof(buffer));

  // Place the ZBI at an 8-byte aligned (not 64 KiB aligned) start address.
  uint8_t* zbi_start = buffer + ZBI_ALIGNMENT;
  uint8_t* relocate_start = buffer + ZIRCON_BOOT_KERNEL_ALIGN;
  memcpy(zbi_start, &test_kernel, sizeof(test_kernel));

  const size_t expected_capacity =
      (ZIRCON_BOOT_KERNEL_ALIGN - ZBI_ALIGNMENT) + TestZbiKernel::RequiredBufferSize();
  size_t capacity = expected_capacity - 1;
  ASSERT_EQ(RelocateKernelToTail(reinterpret_cast<zbi_header_t*>(zbi_start), &capacity), nullptr);
  ASSERT_EQ(capacity, expected_capacity);

  void* entry = RelocateKernelToTail(reinterpret_cast<zbi_header_t*>(zbi_start), &capacity);
  ASSERT_EQ(entry, relocate_start + kKernelEntryValue);
  ASSERT_EQ(capacity, expected_capacity);
  ASSERT_NO_FATAL_FAILURE(VerifyRelocatedKernel(test_kernel, zbi_start, relocate_start));
}

}  // namespace
