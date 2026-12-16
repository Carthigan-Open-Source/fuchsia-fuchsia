// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/lib/escher/util/fuchsia_utils.h"

#include <fidl/fuchsia.images2/cpp/fidl.h>

#include <array>

#include <gtest/gtest.h>

namespace escher {
namespace {

TEST(FuchsiaUtilsTest, FromSysmemColorSpace) {
  EXPECT_EQ(FromSysmemColorSpace(fuchsia_images2::ColorSpace::kInvalid), ColorSpace::kInvalid);
  EXPECT_EQ(FromSysmemColorSpace(fuchsia_images2::ColorSpace::kSrgb), ColorSpace::kSrgb);
  EXPECT_EQ(FromSysmemColorSpace(fuchsia_images2::ColorSpace::kRec601Ntsc),
            ColorSpace::kRec601Ntsc);
  EXPECT_EQ(FromSysmemColorSpace(fuchsia_images2::ColorSpace::kRec601NtscFullRange),
            ColorSpace::kRec601NtscFullRange);
  EXPECT_EQ(FromSysmemColorSpace(fuchsia_images2::ColorSpace::kRec601Pal), ColorSpace::kRec601Pal);
  EXPECT_EQ(FromSysmemColorSpace(fuchsia_images2::ColorSpace::kRec601PalFullRange),
            ColorSpace::kRec601PalFullRange);
  EXPECT_EQ(FromSysmemColorSpace(fuchsia_images2::ColorSpace::kRec709), ColorSpace::kRec709);
  EXPECT_EQ(FromSysmemColorSpace(fuchsia_images2::ColorSpace::kRec2020), ColorSpace::kRec2020);
  EXPECT_EQ(FromSysmemColorSpace(fuchsia_images2::ColorSpace::kRec2100), ColorSpace::kRec2100);
  EXPECT_EQ(FromSysmemColorSpace(fuchsia_images2::ColorSpace::kPassthrough),
            ColorSpace::kPassThrough);
  EXPECT_EQ(FromSysmemColorSpace(fuchsia_images2::ColorSpace::kDoNotCare), ColorSpace::kDoNotCare);

  // Unknown flexible enum ordinals map to `kInvalid`.
  EXPECT_EQ(FromSysmemColorSpace(static_cast<fuchsia_images2::ColorSpace>(0x12345678)),
            ColorSpace::kInvalid);
}

TEST(FuchsiaUtilsTest, GetDefaultImageFormatConstraintsInfoColorSpaces) {
  vk::ImageCreateInfo rgb_info;
  rgb_info.setFormat(vk::Format::eR8G8B8A8Srgb).setUsage(vk::ImageUsageFlagBits::eSampled);
  const vk::ImageFormatConstraintsInfoFUCHSIA rgb_constraints =
      GetDefaultImageFormatConstraintsInfo(rgb_info);
  ASSERT_EQ(rgb_constraints.colorSpaceCount, 1u);
  ASSERT_NE(rgb_constraints.pColorSpaces, nullptr);
  EXPECT_EQ(rgb_constraints.pColorSpaces[0].colorSpace,
            static_cast<uint32_t>(fuchsia_images2::ColorSpace::kSrgb));

  vk::ImageCreateInfo yuv_info;
  yuv_info.setFormat(vk::Format::eG8B8R82Plane420Unorm).setUsage(vk::ImageUsageFlagBits::eSampled);
  const vk::ImageFormatConstraintsInfoFUCHSIA yuv_constraints =
      GetDefaultImageFormatConstraintsInfo(yuv_info);
  constexpr std::array<fuchsia_images2::ColorSpace, 5> kExpectedYuvColorSpaces = {
      fuchsia_images2::ColorSpace::kRec709,
      fuchsia_images2::ColorSpace::kRec601Ntsc,
      fuchsia_images2::ColorSpace::kRec601NtscFullRange,
      fuchsia_images2::ColorSpace::kRec601Pal,
      fuchsia_images2::ColorSpace::kRec601PalFullRange,
  };
  ASSERT_EQ(yuv_constraints.colorSpaceCount, kExpectedYuvColorSpaces.size());
  ASSERT_NE(yuv_constraints.pColorSpaces, nullptr);
  for (size_t i = 0; i < kExpectedYuvColorSpaces.size(); ++i) {
    EXPECT_EQ(yuv_constraints.pColorSpaces[i].colorSpace,
              static_cast<uint32_t>(kExpectedYuvColorSpaces[i]));
  }
}

}  // namespace
}  // namespace escher
