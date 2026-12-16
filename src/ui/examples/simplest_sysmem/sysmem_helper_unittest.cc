// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/examples/simplest_sysmem/sysmem_helper.h"

#include <fidl/fuchsia.images2/cpp/fidl.h>
#include <fidl/fuchsia.math/cpp/fidl.h>
#include <fidl/fuchsia.sysmem2/cpp/fidl.h>
#include <lib/zx/time.h>
#include <lib/zx/vmo.h>
#include <zircon/syscalls/object.h>

#include <array>
#include <cstdint>
#include <vector>

#include <gtest/gtest.h>

namespace sysmem_helper {
namespace {

TEST(SysmemHelperTest, BufferCollectionImportExportTokensNewCreatesPeeredEventpairs) {
  BufferCollectionImportExportTokens tokens = BufferCollectionImportExportTokens::New();
  ASSERT_TRUE(tokens.export_token.value().is_valid());
  ASSERT_TRUE(tokens.import_token.value().is_valid());

  zx_info_handle_basic_t export_info{};
  ASSERT_EQ(tokens.export_token.value().get_info(ZX_INFO_HANDLE_BASIC, &export_info,
                                                 sizeof(export_info), nullptr, nullptr),
            ZX_OK);
  zx_info_handle_basic_t import_info{};
  ASSERT_EQ(tokens.import_token.value().get_info(ZX_INFO_HANDLE_BASIC, &import_info,
                                                 sizeof(import_info), nullptr, nullptr),
            ZX_OK);
  EXPECT_EQ(export_info.related_koid, import_info.koid);
  EXPECT_EQ(import_info.related_koid, export_info.koid);

  ASSERT_EQ(tokens.export_token.value().signal_peer(0, ZX_USER_SIGNAL_0), ZX_OK);
  zx_signals_t observed = 0;
  ASSERT_EQ(
      tokens.import_token.value().wait_one(ZX_USER_SIGNAL_0, zx::time::infinite_past(), &observed),
      ZX_OK);
  EXPECT_NE(observed & ZX_USER_SIGNAL_0, 0u);
}

TEST(SysmemHelperTest, CreateDefaultConstraintsPopulatesAllFields) {
  constexpr uint32_t kBufferCount = 2;
  constexpr uint32_t kWidth = 320;
  constexpr uint32_t kHeight = 240;
  constexpr uint32_t kBytesPerPixel = 4;
  const auto kPixelFormat = fuchsia_images2::PixelFormat::kB8G8R8A8;

  BufferCollectionConstraints constraints = CreateDefaultConstraints(BufferConstraint{
      .buffer_count = kBufferCount,
      .image_width = kWidth,
      .image_height = kHeight,
      .bytes_per_pixel = kBytesPerPixel,
      .pixel_format_type = kPixelFormat,
  });

  ASSERT_TRUE(constraints.buffer_memory_constraints().has_value());
  EXPECT_EQ(constraints.buffer_memory_constraints()->cpu_domain_supported(), true);
  EXPECT_EQ(constraints.buffer_memory_constraints()->ram_domain_supported(), true);

  ASSERT_TRUE(constraints.usage().has_value());
  EXPECT_EQ(constraints.usage()->cpu(),
            fuchsia_sysmem2::kCpuUsageReadOften | fuchsia_sysmem2::kCpuUsageWriteOften);
  EXPECT_EQ(constraints.min_buffer_count(), kBufferCount);

  ASSERT_TRUE(constraints.image_format_constraints().has_value());
  ASSERT_EQ(constraints.image_format_constraints()->size(), 1u);

  const auto& image_constraints = constraints.image_format_constraints()->at(0);
  ASSERT_TRUE(image_constraints.color_spaces().has_value());
  ASSERT_EQ(image_constraints.color_spaces()->size(), 1u);
  EXPECT_EQ(image_constraints.color_spaces()->at(0), fuchsia_images2::ColorSpace::kSrgb);
  EXPECT_EQ(image_constraints.pixel_format(), kPixelFormat);
  EXPECT_EQ(image_constraints.pixel_format_modifier(),
            fuchsia_images2::PixelFormatModifier::kLinear);
  EXPECT_EQ(image_constraints.required_min_size(), fuchsia_math::SizeU(kWidth, kHeight));
  EXPECT_EQ(image_constraints.required_max_size(), fuchsia_math::SizeU(kWidth, kHeight));
  EXPECT_EQ(image_constraints.bytes_per_row_divisor(), kBytesPerPixel);
}

TEST(SysmemHelperTest, MapHostPointerUnsetBuffersInvokesNullCallback) {
  BufferCollectionInfo info;
  bool called = false;
  uint8_t* mapped_ptr = reinterpret_cast<uint8_t*>(0x1);
  uint64_t mapped_size = 123;

  MapHostPointer(info, 0, [&](uint8_t* ptr, uint64_t size) {
    called = true;
    mapped_ptr = ptr;
    mapped_size = size;
  });

  EXPECT_TRUE(called);
  EXPECT_EQ(mapped_ptr, nullptr);
  EXPECT_EQ(mapped_size, 0u);
}

TEST(SysmemHelperTest, MapHostPointerOutOfBoundsInvokesNullCallback) {
  BufferCollectionInfo info;
  info.buffers().emplace(1);

  bool called = false;
  uint8_t* mapped_ptr = reinterpret_cast<uint8_t*>(0x1);
  uint64_t mapped_size = 123;

  MapHostPointer(info, 1, [&](uint8_t* ptr, uint64_t size) {
    called = true;
    mapped_ptr = ptr;
    mapped_size = size;
  });

  EXPECT_TRUE(called);
  EXPECT_EQ(mapped_ptr, nullptr);
  EXPECT_EQ(mapped_size, 0u);
}

TEST(SysmemHelperTest, MapHostPointerMapsWritesAndUnmapsVmo) {
  constexpr uint64_t kVmoSize = 4096;
  zx::vmo vmo;
  ASSERT_EQ(zx::vmo::create(kVmoSize, 0, &vmo), ZX_OK);

  zx::vmo verify_vmo;
  ASSERT_EQ(vmo.duplicate(ZX_RIGHT_SAME_RIGHTS, &verify_vmo), ZX_OK);

  BufferCollectionInfo info;
  info.settings().emplace().buffer_settings().emplace().size_bytes(kVmoSize);
  fuchsia_sysmem2::VmoBuffer vmo_buffer;
  vmo_buffer.vmo(std::move(vmo));
  info.buffers().emplace().push_back(std::move(vmo_buffer));

  constexpr std::array<uint8_t, 4> kPattern = {0x12, 0x34, 0x56, 0x78};
  bool called = false;
  MapHostPointer(info, 0, [&](uint8_t* ptr, uint64_t size) {
    called = true;
    ASSERT_NE(ptr, nullptr);
    ASSERT_EQ(size, kVmoSize);
    for (size_t i = 0; i < kPattern.size(); ++i) {
      ptr[i] = kPattern[i];
    }
    ptr[kVmoSize - 1] = 0xAB;
  });
  EXPECT_TRUE(called);

  std::vector<uint8_t> read_back(kVmoSize, 0);
  ASSERT_EQ(verify_vmo.read(read_back.data(), 0, kVmoSize), ZX_OK);
  EXPECT_EQ(read_back[0], kPattern[0]);
  EXPECT_EQ(read_back[1], kPattern[1]);
  EXPECT_EQ(read_back[2], kPattern[2]);
  EXPECT_EQ(read_back[3], kPattern[3]);
  EXPECT_EQ(read_back[kVmoSize - 1], 0xAB);
}

}  // namespace
}  // namespace sysmem_helper
