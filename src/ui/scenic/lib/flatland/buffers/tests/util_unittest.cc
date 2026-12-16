// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/flatland/buffers/util.h"

#include <cstdint>
#include <functional>
#include <limits>
#include <optional>
#include <utility>
#include <vector>

#include <gtest/gtest.h>

namespace flatland {
namespace {

constexpr uint32_t kWidth = 32;
constexpr uint32_t kHeight = 32;
constexpr uint32_t kBytesPerPixel = 4;
constexpr uint32_t kBufferCount = 2;
constexpr uint64_t kImageSizeBytes = uint64_t{kWidth} * kHeight * kBytesPerPixel;

// Returns a synthetic allocated `BufferCollectionInfo` for `kBufferCount` linear `kB8G8R8A8`
// buffers whose `size_bytes` exactly fits a `kWidth` x `kHeight` image, and whose image format
// constraints allow images up to twice that size in each dimension.
fuchsia_sysmem2::BufferCollectionInfo CreateValidSysmemInfo() {
  fuchsia_sysmem2::BufferCollectionInfo info;
  info.buffers() = std::vector<fuchsia_sysmem2::VmoBuffer>(kBufferCount);

  fuchsia_sysmem2::BufferMemorySettings buffer_settings;
  buffer_settings.size_bytes() = kImageSizeBytes;
  buffer_settings.raw_vmo_size() = kImageSizeBytes * 2;

  fuchsia_sysmem2::ImageFormatConstraints image_constraints;
  image_constraints.pixel_format() = fuchsia_images2::PixelFormat::kB8G8R8A8;
  image_constraints.pixel_format_modifier() = fuchsia_images2::PixelFormatModifier::kLinear;
  image_constraints.min_size() = fuchsia_math::SizeU(1, 1);
  image_constraints.max_size() = fuchsia_math::SizeU(kWidth * 2, kHeight * 2);
  image_constraints.size_alignment() = fuchsia_math::SizeU(1, 1);
  image_constraints.max_width_times_height() = uint64_t{kWidth} * 2 * kHeight * 2;
  image_constraints.min_bytes_per_row() = 0;
  image_constraints.max_bytes_per_row() = kWidth * 2 * kBytesPerPixel;
  image_constraints.bytes_per_row_divisor() = 1;

  fuchsia_sysmem2::SingleBufferSettings settings;
  settings.buffer_settings() = std::move(buffer_settings);
  settings.image_format_constraints() = std::move(image_constraints);
  info.settings() = std::move(settings);
  return info;
}

allocation::ImageMetadata CreateMetadata(uint32_t width = kWidth, uint32_t height = kHeight,
                                         uint32_t vmo_index = 0) {
  allocation::ImageMetadata metadata;
  metadata.vmo_index = vmo_index;
  metadata.width = width;
  metadata.height = height;
  return metadata;
}

fuchsia_sysmem2::BufferMemorySettings& BufferSettings(fuchsia_sysmem2::BufferCollectionInfo& info) {
  return *info.settings()->buffer_settings();
}

fuchsia_sysmem2::ImageFormatConstraints& ImageConstraints(
    fuchsia_sysmem2::BufferCollectionInfo& info) {
  return *info.settings()->image_format_constraints();
}

TEST(SysmemSettingsValidationTest, AcceptsCompleteSettings) {
  auto info = CreateValidSysmemInfo();
  constexpr uint32_t kTestBufferCount = 3;
  constexpr uint64_t kTestSizeBytes = 8192;
  constexpr uint64_t kTestRawVmoSize = 12288;
  constexpr uint32_t kMinWidth = 2;
  constexpr uint32_t kMinHeight = 3;
  constexpr uint32_t kMaxWidth = 64;
  constexpr uint32_t kMaxHeight = 96;
  constexpr uint32_t kAlignWidth = 4;
  constexpr uint32_t kAlignHeight = 8;
  constexpr uint64_t kMaxArea = 5000;
  constexpr uint32_t kMinBytesPerRow = 128;
  constexpr uint32_t kMaxBytesPerRow = 512;
  constexpr uint32_t kBytesPerRowDivisor = 16;

  info.buffers() = std::vector<fuchsia_sysmem2::VmoBuffer>(kTestBufferCount);
  BufferSettings(info).size_bytes() = kTestSizeBytes;
  BufferSettings(info).raw_vmo_size() = kTestRawVmoSize;
  ImageConstraints(info).min_size() = fuchsia_math::SizeU(kMinWidth, kMinHeight);
  ImageConstraints(info).max_size() = fuchsia_math::SizeU(kMaxWidth, kMaxHeight);
  ImageConstraints(info).size_alignment() = fuchsia_math::SizeU(kAlignWidth, kAlignHeight);
  ImageConstraints(info).max_width_times_height() = kMaxArea;
  ImageConstraints(info).min_bytes_per_row() = kMinBytesPerRow;
  ImageConstraints(info).max_bytes_per_row() = kMaxBytesPerRow;
  ImageConstraints(info).bytes_per_row_divisor() = kBytesPerRowDivisor;

  const auto constraints = ExtractValidatedSysmemImageConstraints(info);
  ASSERT_TRUE(constraints.has_value());
  EXPECT_EQ(constraints->buffer_count(), kTestBufferCount);
  EXPECT_EQ(constraints->size_bytes(), kTestSizeBytes);
  EXPECT_EQ(constraints->raw_vmo_size(), kTestRawVmoSize);
  EXPECT_EQ(constraints->pixel_format(), fuchsia_images2::PixelFormat::kB8G8R8A8);
  EXPECT_EQ(constraints->pixel_format_modifier(), fuchsia_images2::PixelFormatModifier::kLinear);
  EXPECT_EQ(constraints->stride_bytes_per_width_pixel(), kBytesPerPixel);
  EXPECT_EQ(constraints->min_width(), kMinWidth);
  EXPECT_EQ(constraints->min_height(), kMinHeight);
  EXPECT_EQ(constraints->max_width(), kMaxWidth);
  EXPECT_EQ(constraints->max_height(), kMaxHeight);
  EXPECT_EQ(constraints->size_alignment_width(), kAlignWidth);
  EXPECT_EQ(constraints->size_alignment_height(), kAlignHeight);
  EXPECT_EQ(constraints->max_width_times_height(), kMaxArea);
  EXPECT_EQ(constraints->min_bytes_per_row(), kMinBytesPerRow);
  EXPECT_EQ(constraints->max_bytes_per_row(), kMaxBytesPerRow);
  EXPECT_EQ(constraints->bytes_per_row_divisor(), kBytesPerRowDivisor);
  EXPECT_EQ(ValidateImageMetadataAgainstConstraints(CreateMetadata(), *constraints), std::nullopt);

  // Omitting `pixel_format_modifier` defaults to linear.
  ImageConstraints(info).pixel_format_modifier().reset();
  const auto linear_default = ExtractValidatedSysmemImageConstraints(info);
  ASSERT_TRUE(linear_default.has_value());
  EXPECT_EQ(linear_default->pixel_format_modifier(), fuchsia_images2::PixelFormatModifier::kLinear);
  EXPECT_EQ(ValidateImageMetadataAgainstConstraints(CreateMetadata(), *linear_default),
            std::nullopt);
}

TEST(SysmemSettingsValidationTest, RejectsMissingOrZeroFields) {
  using Mutator = std::function<void(fuchsia_sysmem2::BufferCollectionInfo&)>;
  const std::vector<std::pair<const char*, Mutator>> cases = {
      {"missing buffers", [](auto& info) { info.buffers().reset(); }},
      {"empty buffers", [](auto& info) { info.buffers()->clear(); }},
      {"missing settings", [](auto& info) { info.settings().reset(); }},
      {"missing buffer_settings", [](auto& info) { info.settings()->buffer_settings().reset(); }},
      {"missing image_format_constraints",
       [](auto& info) { info.settings()->image_format_constraints().reset(); }},
      {"missing size_bytes", [](auto& info) { BufferSettings(info).size_bytes().reset(); }},
      {"zero size_bytes", [](auto& info) { BufferSettings(info).size_bytes() = 0; }},
      {"missing raw_vmo_size", [](auto& info) { BufferSettings(info).raw_vmo_size().reset(); }},
      {"zero raw_vmo_size", [](auto& info) { BufferSettings(info).raw_vmo_size() = 0; }},
      {"missing pixel_format", [](auto& info) { ImageConstraints(info).pixel_format().reset(); }},
      {"missing min_size", [](auto& info) { ImageConstraints(info).min_size().reset(); }},
      {"missing max_size", [](auto& info) { ImageConstraints(info).max_size().reset(); }},
      {"missing size_alignment",
       [](auto& info) { ImageConstraints(info).size_alignment().reset(); }},
      {"zero size_alignment width",
       [](auto& info) { ImageConstraints(info).size_alignment()->width() = 0; }},
      {"zero size_alignment height",
       [](auto& info) { ImageConstraints(info).size_alignment()->height() = 0; }},
      {"missing max_width_times_height",
       [](auto& info) { ImageConstraints(info).max_width_times_height().reset(); }},
      {"missing min_bytes_per_row",
       [](auto& info) { ImageConstraints(info).min_bytes_per_row().reset(); }},
      {"missing max_bytes_per_row",
       [](auto& info) { ImageConstraints(info).max_bytes_per_row().reset(); }},
      {"missing bytes_per_row_divisor",
       [](auto& info) { ImageConstraints(info).bytes_per_row_divisor().reset(); }},
      {"zero bytes_per_row_divisor",
       [](auto& info) { ImageConstraints(info).bytes_per_row_divisor() = 0; }},
  };

  for (const auto& [name, mutate] : cases) {
    SCOPED_TRACE(name);
    auto info = CreateValidSysmemInfo();
    mutate(info);
    EXPECT_FALSE(ExtractValidatedSysmemImageConstraints(info).has_value());
  }
}

TEST(SysmemSettingsValidationTest, RejectsUnsupportedPixelFormat) {
  auto info = CreateValidSysmemInfo();
  ImageConstraints(info).pixel_format() = fuchsia_images2::PixelFormat::kMjpeg;
  EXPECT_FALSE(ExtractValidatedSysmemImageConstraints(info).has_value());
}

TEST(ImageMetadataValidationTest, RejectsZeroDimensions) {
  const auto constraints = ExtractValidatedSysmemImageConstraints(CreateValidSysmemInfo());
  ASSERT_TRUE(constraints.has_value());
  EXPECT_EQ(ValidateImageMetadataAgainstConstraints(CreateMetadata(0, kHeight), *constraints),
            ImageConstraintViolation::kZeroDimensions);
  EXPECT_EQ(ValidateImageMetadataAgainstConstraints(CreateMetadata(kWidth, 0), *constraints),
            ImageConstraintViolation::kZeroDimensions);
}

TEST(ImageMetadataValidationTest, RejectsOutOfBoundsVmoIndex) {
  const auto constraints = ExtractValidatedSysmemImageConstraints(CreateValidSysmemInfo());
  ASSERT_TRUE(constraints.has_value());
  EXPECT_EQ(ValidateImageMetadataAgainstConstraints(
                CreateMetadata(kWidth, kHeight, kBufferCount - 1), *constraints),
            std::nullopt);
  EXPECT_EQ(ValidateImageMetadataAgainstConstraints(CreateMetadata(kWidth, kHeight, kBufferCount),
                                                    *constraints),
            ImageConstraintViolation::kVmoIndexOutOfBounds);
}

TEST(ImageMetadataValidationTest, RejectsDimensionsOutsideMinAndMaxSize) {
  auto info = CreateValidSysmemInfo();
  ImageConstraints(info).min_size() = fuchsia_math::SizeU(2, 4);
  ImageConstraints(info).max_size() = fuchsia_math::SizeU(64, 96);
  ImageConstraints(info).max_width_times_height() = uint64_t{64} * 96;
  ImageConstraints(info).max_bytes_per_row() = 64 * kBytesPerPixel;
  // Keep the image byte size within `size_bytes` so only the size bounds can reject.
  BufferSettings(info).size_bytes() = uint64_t{64} * 96 * kBytesPerPixel;
  const auto constraints = ExtractValidatedSysmemImageConstraints(info);
  ASSERT_TRUE(constraints.has_value());

  EXPECT_EQ(ValidateImageMetadataAgainstConstraints(CreateMetadata(1, 4), *constraints),
            ImageConstraintViolation::kDimensionsOutOfRange);
  EXPECT_EQ(ValidateImageMetadataAgainstConstraints(CreateMetadata(2, 3), *constraints),
            ImageConstraintViolation::kDimensionsOutOfRange);
  EXPECT_EQ(ValidateImageMetadataAgainstConstraints(CreateMetadata(65, 4), *constraints),
            ImageConstraintViolation::kDimensionsOutOfRange);
  EXPECT_EQ(ValidateImageMetadataAgainstConstraints(CreateMetadata(2, 97), *constraints),
            ImageConstraintViolation::kDimensionsOutOfRange);
  EXPECT_EQ(ValidateImageMetadataAgainstConstraints(CreateMetadata(2, 4), *constraints),
            std::nullopt);
  EXPECT_EQ(ValidateImageMetadataAgainstConstraints(CreateMetadata(64, 96), *constraints),
            std::nullopt);
}

TEST(ImageMetadataValidationTest, RejectsDimensionsNotMultipleOfSizeAlignment) {
  auto info = CreateValidSysmemInfo();
  ImageConstraints(info).size_alignment() = fuchsia_math::SizeU(2, 4);
  const auto constraints = ExtractValidatedSysmemImageConstraints(info);
  ASSERT_TRUE(constraints.has_value());

  EXPECT_EQ(
      ValidateImageMetadataAgainstConstraints(CreateMetadata(kWidth - 1, kHeight), *constraints),
      ImageConstraintViolation::kDimensionsUnaligned);
  EXPECT_EQ(
      ValidateImageMetadataAgainstConstraints(CreateMetadata(kWidth, kHeight - 2), *constraints),
      ImageConstraintViolation::kDimensionsUnaligned);
  EXPECT_EQ(ValidateImageMetadataAgainstConstraints(CreateMetadata(kWidth - 2, kHeight - 4),
                                                    *constraints),
            std::nullopt);
}

TEST(ImageMetadataValidationTest, RejectsAreaAboveMaxWidthTimesHeight) {
  auto info = CreateValidSysmemInfo();
  ImageConstraints(info).max_width_times_height() = uint64_t{kWidth} * kHeight - 1;
  const auto constraints = ExtractValidatedSysmemImageConstraints(info);
  ASSERT_TRUE(constraints.has_value());

  EXPECT_EQ(ValidateImageMetadataAgainstConstraints(CreateMetadata(), *constraints),
            ImageConstraintViolation::kAreaExceedsMax);
  EXPECT_EQ(
      ValidateImageMetadataAgainstConstraints(CreateMetadata(kWidth, kHeight - 1), *constraints),
      std::nullopt);

  // Verify area multiplication widens to `uint64_t`: `65536u * 65536u` would wrap to 0 in
  // `uint32_t`, while `65536 * 65535` fits within `UINT32_MAX`.
  auto wide_info = CreateValidSysmemInfo();
  ImageConstraints(wide_info).pixel_format() = fuchsia_images2::PixelFormat::kR8;
  ImageConstraints(wide_info).max_size() = fuchsia_math::SizeU(65536, 65536);
  ImageConstraints(wide_info).max_width_times_height() = std::numeric_limits<uint32_t>::max();
  ImageConstraints(wide_info).max_bytes_per_row() = 65536;
  BufferSettings(wide_info).size_bytes() = uint64_t{1} << 33;
  const auto wide_constraints = ExtractValidatedSysmemImageConstraints(wide_info);
  ASSERT_TRUE(wide_constraints.has_value());
  EXPECT_EQ(
      ValidateImageMetadataAgainstConstraints(CreateMetadata(65536, 65536), *wide_constraints),
      ImageConstraintViolation::kAreaExceedsMax);
  EXPECT_EQ(
      ValidateImageMetadataAgainstConstraints(CreateMetadata(65536, 65535), *wide_constraints),
      std::nullopt);
}

TEST(ImageMetadataValidationTest, RejectsRowBytesAboveMaxBytesPerRow) {
  auto info = CreateValidSysmemInfo();
  ImageConstraints(info).max_bytes_per_row() = kWidth * kBytesPerPixel - 1;
  const auto constraints = ExtractValidatedSysmemImageConstraints(info);
  ASSERT_TRUE(constraints.has_value());

  EXPECT_EQ(ValidateImageMetadataAgainstConstraints(CreateMetadata(), *constraints),
            ImageConstraintViolation::kRowBytesExceedsMax);
  EXPECT_EQ(
      ValidateImageMetadataAgainstConstraints(CreateMetadata(kWidth - 1, kHeight), *constraints),
      std::nullopt);

  // A 17-pixel row needs 68 bytes, which `bytes_per_row_divisor` pads up to 128 bytes.
  auto padded_info = CreateValidSysmemInfo();
  ImageConstraints(padded_info).bytes_per_row_divisor() = 64;
  ImageConstraints(padded_info).max_bytes_per_row() = 64;
  const auto padded_constraints = ExtractValidatedSysmemImageConstraints(padded_info);
  ASSERT_TRUE(padded_constraints.has_value());

  EXPECT_EQ(
      ValidateImageMetadataAgainstConstraints(CreateMetadata(17, kHeight), *padded_constraints),
      ImageConstraintViolation::kRowBytesExceedsMax);
  EXPECT_EQ(
      ValidateImageMetadataAgainstConstraints(CreateMetadata(16, kHeight), *padded_constraints),
      std::nullopt);
}

TEST(ImageMetadataValidationTest, RejectsImageLargerThanSizeBytes) {
  const auto constraints = ExtractValidatedSysmemImageConstraints(CreateValidSysmemInfo());
  ASSERT_TRUE(constraints.has_value());
  ASSERT_EQ(constraints->size_bytes(), kImageSizeBytes);
  EXPECT_EQ(ValidateImageMetadataAgainstConstraints(CreateMetadata(), *constraints), std::nullopt);
  // Both dimensions are within `max_size`, but the image no longer fits in `size_bytes`.
  EXPECT_EQ(
      ValidateImageMetadataAgainstConstraints(CreateMetadata(kWidth, kHeight + 1), *constraints),
      ImageConstraintViolation::kImageSizeExceedsBufferSize);
  EXPECT_EQ(
      ValidateImageMetadataAgainstConstraints(CreateMetadata(kWidth + 1, kHeight), *constraints),
      ImageConstraintViolation::kImageSizeExceedsBufferSize);
}

TEST(ImageMetadataValidationTest, RejectsImageSizeOverflow) {
  auto info = CreateValidSysmemInfo();
  constexpr uint32_t kMax = std::numeric_limits<uint32_t>::max();
  ImageConstraints(info).pixel_format() = fuchsia_images2::PixelFormat::kNv12;
  ImageConstraints(info).pixel_format_modifier() = fuchsia_images2::PixelFormatModifier::kLinear;
  ImageConstraints(info).max_size() = fuchsia_math::SizeU(kMax, kMax);
  ImageConstraints(info).max_width_times_height() = std::numeric_limits<uint64_t>::max();
  ImageConstraints(info).max_bytes_per_row() = kMax;
  BufferSettings(info).size_bytes() = std::numeric_limits<uint64_t>::max();
  const auto constraints = ExtractValidatedSysmemImageConstraints(info);
  ASSERT_TRUE(constraints.has_value());

  // Linear NV12 computes `(height + ceil(height / 2)) * bytes_per_row`, which overflows `uint64_t`
  // at `(0xFFFFFFFF, 0xFFFFFFFF)` and makes `ImageFormatImageSizeChecked()` return invalid.
  EXPECT_EQ(ValidateImageMetadataAgainstConstraints(CreateMetadata(kMax, kMax), *constraints),
            ImageConstraintViolation::kImageSizeExceedsBufferSize);
}

TEST(ImageMetadataValidationTest, MinBytesPerRowCountsTowardImageSize) {
  auto info = CreateValidSysmemInfo();
  ImageConstraints(info).min_bytes_per_row() = kWidth * kBytesPerPixel * 2;
  const auto constraints = ExtractValidatedSysmemImageConstraints(info);
  ASSERT_TRUE(constraints.has_value());

  EXPECT_EQ(ValidateImageMetadataAgainstConstraints(CreateMetadata(), *constraints),
            ImageConstraintViolation::kImageSizeExceedsBufferSize);
  EXPECT_EQ(
      ValidateImageMetadataAgainstConstraints(CreateMetadata(kWidth, kHeight / 2), *constraints),
      std::nullopt);
}

TEST(ImageMetadataValidationTest, RejectsRowBytesOverflow) {
  auto info = CreateValidSysmemInfo();
  constexpr uint32_t kMax = std::numeric_limits<uint32_t>::max();
  ImageConstraints(info).max_size() = fuchsia_math::SizeU(kMax, kMax);
  ImageConstraints(info).max_width_times_height() = std::numeric_limits<uint64_t>::max();
  ImageConstraints(info).max_bytes_per_row() = kMax;
  ImageConstraints(info).bytes_per_row_divisor() = 8;
  const auto constraints = ExtractValidatedSysmemImageConstraints(info);
  ASSERT_TRUE(constraints.has_value());

  // `kBytesPerPixel * width` does not fit in `uint32_t`.
  EXPECT_EQ(ValidateImageMetadataAgainstConstraints(CreateMetadata(kMax / 2, 1), *constraints),
            ImageConstraintViolation::kRowBytesOverflow);
  // `kBytesPerPixel * width` (0xFFFFFFFC) fits, but rounding up to `bytes_per_row_divisor` does
  // not.
  EXPECT_EQ(ValidateImageMetadataAgainstConstraints(CreateMetadata(kMax / kBytesPerPixel, 1),
                                                    *constraints),
            ImageConstraintViolation::kRowAlignmentOverflow);
}

TEST(ImageMetadataValidationTest, AcceptsGoldfishOptimalModifier) {
  auto info = CreateValidSysmemInfo();
  ImageConstraints(info).pixel_format_modifier() =
      fuchsia_images2::PixelFormatModifier::kGoogleGoldfishOptimal;
  const auto constraints = ExtractValidatedSysmemImageConstraints(info);
  ASSERT_TRUE(constraints.has_value());

  EXPECT_EQ(ValidateImageMetadataAgainstConstraints(CreateMetadata(), *constraints), std::nullopt);
  EXPECT_EQ(
      ValidateImageMetadataAgainstConstraints(CreateMetadata(kWidth, kHeight + 1), *constraints),
      ImageConstraintViolation::kImageSizeExceedsBufferSize);
}

TEST(ImageMetadataValidationTest, UsesTiledModifierImageSize) {
  auto info = CreateValidSysmemInfo();
  ImageConstraints(info).pixel_format_modifier() =
      fuchsia_images2::PixelFormatModifier::kArmAfbc16X16;

  // A 32x32 AFBC 16x16 image has a 4096 byte body plus 64 bytes of block headers padded to 1024
  // bytes, so it does not fit in the linear image size.
  constexpr uint64_t kAfbcImageSizeBytes = kImageSizeBytes + 1024;
  const auto too_small = ExtractValidatedSysmemImageConstraints(info);
  ASSERT_TRUE(too_small.has_value());
  EXPECT_EQ(ValidateImageMetadataAgainstConstraints(CreateMetadata(), *too_small),
            ImageConstraintViolation::kImageSizeExceedsBufferSize);

  BufferSettings(info).size_bytes() = kAfbcImageSizeBytes;
  const auto exact_fit = ExtractValidatedSysmemImageConstraints(info);
  ASSERT_TRUE(exact_fit.has_value());
  EXPECT_EQ(ValidateImageMetadataAgainstConstraints(CreateMetadata(), *exact_fit), std::nullopt);
}

}  // namespace
}  // namespace flatland
