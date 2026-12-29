// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/lib/escher/renderer/sampler_cache.h"

#include <vector>

#include <gtest/gtest.h>

#include "src/ui/lib/escher/impl/vulkan_utils.h"
#include "src/ui/lib/escher/test/common/gtest_escher.h"
#include "src/ui/lib/escher/vk/color_space.h"

#include "vulkan/vulkan.hpp"

namespace {
using namespace escher;

namespace {

bool SupportsLinearFilter(Escher* escher, vk::Format format) {
  constexpr vk::FormatFeatureFlags kLinearYuvFeatures =
      vk::FormatFeatureFlagBits::eSampledImageFilterLinear |
      vk::FormatFeatureFlagBits::eSampledImageYcbcrConversionLinearFilter;
  return (escher->vk_physical_device().getFormatProperties(format).optimalTilingFeatures &
          kLinearYuvFeatures) == kLinearYuvFeatures;
}

std::vector<vk::Format> SupportedYuvFormats(Escher* escher) {
  std::vector<vk::Format> supported;
  if (!escher->allow_ycbcr()) {
    return supported;
  }
  constexpr vk::Format kCandidates[] = {
      vk::Format::eG8B8R83Plane420Unorm,
      vk::Format::eG8B8R82Plane420Unorm,
      vk::Format::eG8B8G8R8422Unorm,
  };
  for (vk::Format format : kCandidates) {
    if (impl::IsYuvConversionSupported(escher->vk_physical_device(), format)) {
      supported.push_back(format);
    }
  }
  return supported;
}

using SamplerCacheTest = test::TestWithVkValidationLayer;

}  // namespace

TEST(SamplerCache, CanonicalizeComponentMapping) {
  constexpr vk::ComponentMapping kCanonicalExplicitIdentity = impl::CanonicalizeComponentMapping(
      vk::ComponentMapping{vk::ComponentSwizzle::eR, vk::ComponentSwizzle::eG,
                           vk::ComponentSwizzle::eB, vk::ComponentSwizzle::eA});
  static_assert(kCanonicalExplicitIdentity.r == vk::ComponentSwizzle::eIdentity);
  static_assert(kCanonicalExplicitIdentity.g == vk::ComponentSwizzle::eIdentity);
  static_assert(kCanonicalExplicitIdentity.b == vk::ComponentSwizzle::eIdentity);
  static_assert(kCanonicalExplicitIdentity.a == vk::ComponentSwizzle::eIdentity);

  EXPECT_EQ(impl::CanonicalizeComponentMapping(vk::ComponentMapping{}), vk::ComponentMapping{});
  EXPECT_EQ(kCanonicalExplicitIdentity, vk::ComponentMapping{});

  // Each channel independently normalizes its own identity enum while leaving other channels
  // intact.
  EXPECT_EQ(impl::CanonicalizeComponentMapping(
                vk::ComponentMapping{vk::ComponentSwizzle::eR, vk::ComponentSwizzle::eB,
                                     vk::ComponentSwizzle::eA, vk::ComponentSwizzle::eG}),
            (vk::ComponentMapping{vk::ComponentSwizzle::eIdentity, vk::ComponentSwizzle::eB,
                                  vk::ComponentSwizzle::eA, vk::ComponentSwizzle::eG}));
  EXPECT_EQ(impl::CanonicalizeComponentMapping(
                vk::ComponentMapping{vk::ComponentSwizzle::eB, vk::ComponentSwizzle::eG,
                                     vk::ComponentSwizzle::eR, vk::ComponentSwizzle::eOne}),
            (vk::ComponentMapping{vk::ComponentSwizzle::eB, vk::ComponentSwizzle::eIdentity,
                                  vk::ComponentSwizzle::eR, vk::ComponentSwizzle::eOne}));
  EXPECT_EQ(impl::CanonicalizeComponentMapping(
                vk::ComponentMapping{vk::ComponentSwizzle::eG, vk::ComponentSwizzle::eR,
                                     vk::ComponentSwizzle::eB, vk::ComponentSwizzle::eOne}),
            (vk::ComponentMapping{vk::ComponentSwizzle::eG, vk::ComponentSwizzle::eR,
                                  vk::ComponentSwizzle::eIdentity, vk::ComponentSwizzle::eOne}));
  EXPECT_EQ(impl::CanonicalizeComponentMapping(
                vk::ComponentMapping{vk::ComponentSwizzle::eB, vk::ComponentSwizzle::eR,
                                     vk::ComponentSwizzle::eG, vk::ComponentSwizzle::eA}),
            (vk::ComponentMapping{vk::ComponentSwizzle::eB, vk::ComponentSwizzle::eR,
                                  vk::ComponentSwizzle::eG, vk::ComponentSwizzle::eIdentity}));
  EXPECT_EQ(impl::CanonicalizeComponentMapping(
                vk::ComponentMapping{vk::ComponentSwizzle::eB, vk::ComponentSwizzle::eG,
                                     vk::ComponentSwizzle::eR, vk::ComponentSwizzle::eA}),
            (vk::ComponentMapping{vk::ComponentSwizzle::eB, vk::ComponentSwizzle::eIdentity,
                                  vk::ComponentSwizzle::eR, vk::ComponentSwizzle::eIdentity}));

  // Non-identity cross-channel swizzles and constant `eZero`/`eOne` swizzles are preserved.
  const vk::ComponentMapping kCrossChannel{vk::ComponentSwizzle::eG, vk::ComponentSwizzle::eR,
                                           vk::ComponentSwizzle::eA, vk::ComponentSwizzle::eB};
  EXPECT_EQ(impl::CanonicalizeComponentMapping(kCrossChannel), kCrossChannel);

  const vk::ComponentMapping kZeroOne{vk::ComponentSwizzle::eZero, vk::ComponentSwizzle::eOne,
                                      vk::ComponentSwizzle::eZero, vk::ComponentSwizzle::eOne};
  EXPECT_EQ(impl::CanonicalizeComponentMapping(kZeroOne), kZeroOne);
}

VK_TEST(SamplerCache, LazyCaching) {
  auto escher = test::GetEscher()->GetWeakPtr();

  SamplerCache cache(escher->resource_recycler()->GetWeakPtr());
  size_t expected_cache_size = 0u;

  auto s1 = cache.ObtainSampler(vk::Filter::eNearest, true);
  auto s2 = cache.ObtainSampler(vk::Filter::eNearest, true);
  EXPECT_EQ(s1, s2);
  EXPECT_EQ(++expected_cache_size, cache.size());
  auto s3 = cache.ObtainSampler(vk::Filter::eNearest, false);
  auto s4 = cache.ObtainSampler(vk::Filter::eNearest, false);
  EXPECT_EQ(s3, s4);
  EXPECT_NE(s1, s3);
  EXPECT_EQ(++expected_cache_size, cache.size());
  auto s5 = cache.ObtainSampler(vk::Filter::eLinear, true);
  auto s6 = cache.ObtainSampler(vk::Filter::eLinear, true);
  EXPECT_EQ(s5, s6);
  EXPECT_NE(s1, s5);
  EXPECT_NE(s3, s5);
  EXPECT_EQ(++expected_cache_size, cache.size());
  auto s7 = cache.ObtainSampler(vk::Filter::eLinear, false);
  auto s8 = cache.ObtainSampler(vk::Filter::eLinear, false);
  EXPECT_EQ(s7, s8);
  EXPECT_NE(s1, s7);
  EXPECT_NE(s3, s7);
  EXPECT_NE(s5, s7);
  EXPECT_EQ(++expected_cache_size, cache.size());

  if (escher->allow_ycbcr()) {
    vk::Format format = vk::Format::eG8B8G8R8422Unorm;
    if (impl::IsYuvConversionSupported(escher.get()->vk_physical_device(), format)) {
      // Use eNearest as the filter since it is supported by all platforms.
      auto yuv1 = cache.ObtainYuvSampler(format, vk::Filter::eNearest, ColorSpace::kRec709);
      auto yuv2 = cache.ObtainYuvSampler(format, vk::Filter::eNearest, ColorSpace::kRec709);
      EXPECT_EQ(yuv1, yuv2);
      EXPECT_NE(yuv1, s1);
      EXPECT_NE(yuv1, s3);
      EXPECT_NE(yuv1, s4);
      EXPECT_NE(yuv1, s5);
      EXPECT_EQ(++expected_cache_size, cache.size());

      // A new sampler will be created if the color space type or range changes.
      auto yuv1_601_ntsc =
          cache.ObtainYuvSampler(format, vk::Filter::eNearest, ColorSpace::kRec601Ntsc);
      EXPECT_NE(yuv1, yuv1_601_ntsc);
      EXPECT_EQ(++expected_cache_size, cache.size());

      auto yuv1_601_ntsc_wide =
          cache.ObtainYuvSampler(format, vk::Filter::eNearest, ColorSpace::kRec601NtscFullRange);
      EXPECT_NE(yuv1, yuv1_601_ntsc_wide);
      EXPECT_NE(yuv1_601_ntsc, yuv1_601_ntsc_wide);
      EXPECT_EQ(++expected_cache_size, cache.size());

      // From now on don't bother with EXPECT_NE()... verifying the expected cache size is good
      // enough.
      if (SupportsLinearFilter(escher.get(), format)) {
        auto yuv1_linear = cache.ObtainYuvSampler(format, vk::Filter::eLinear, ColorSpace::kRec709);
        EXPECT_NE(yuv1, yuv1_linear);
        EXPECT_EQ(++expected_cache_size, cache.size());
      } else {
        FX_LOGS(INFO) << "Linear filtering of format " << vk::to_string(format)
                      << " is not supported by physical device. Skip testing obtaining"
                      << " sampler for linear filter.";
      }
    } else {
      FX_LOGS(INFO) << "YCbCr conversion of format " << vk::to_string(format)
                    << " is not supported by physical device. Skip testing obtaining sampler for "
                       "this format.";
    }

    format = vk::Format::eG8B8R82Plane420Unorm;
    if (impl::IsYuvConversionSupported(escher.get()->vk_physical_device(), format)) {
      cache.ObtainYuvSampler(format, vk::Filter::eNearest, ColorSpace::kRec709);
      EXPECT_EQ(++expected_cache_size, cache.size());
      if (SupportsLinearFilter(escher.get(), format)) {
        cache.ObtainYuvSampler(format, vk::Filter::eLinear, ColorSpace::kRec709);
        EXPECT_EQ(++expected_cache_size, cache.size());
      } else {
        FX_LOGS(INFO) << "Linear filtering of format " << vk::to_string(format)
                      << " is not supported by physical device. Skip testing obtaining"
                      << " sampler for linear filter.";
      }
    } else {
      FX_LOGS(INFO) << "YCbCr conversion of format " << vk::to_string(format)
                    << " is not supported by physical device. Skip testing obtaining sampler for "
                       "this format.";
    }
  }
}

VK_TEST_F(SamplerCacheTest, YcbcrComponentMappingCaching) {
  auto escher = test::GetEscher();
  const std::vector<vk::Format> supported_formats = SupportedYuvFormats(escher);
  if (supported_formats.empty()) {
    GTEST_SKIP() << "YCbCr conversion not supported on this device.";
  }

  {
    SamplerCache cache(escher->resource_recycler()->GetWeakPtr());
    size_t expected_cache_size = 0u;
    const vk::Format format = supported_formats[0];

    // Explicit identity swizzles (`eR`/`eG`/`eB`/`eA`) canonicalize to `eIdentity` so
    // semantically identical mappings from different Vulkan ICDs reuse the same sampler.
    const vk::ComponentMapping kExplicitIdentity{vk::ComponentSwizzle::eR, vk::ComponentSwizzle::eG,
                                                 vk::ComponentSwizzle::eB,
                                                 vk::ComponentSwizzle::eA};
    const vk::ComponentMapping kYv12Swizzle{
        vk::ComponentSwizzle::eB, vk::ComponentSwizzle::eIdentity, vk::ComponentSwizzle::eR,
        vk::ComponentSwizzle::eIdentity};
    const vk::ComponentMapping kYv12SwizzleExplicitGA{
        vk::ComponentSwizzle::eB, vk::ComponentSwizzle::eG, vk::ComponentSwizzle::eR,
        vk::ComponentSwizzle::eA};

    auto default_sampler =
        cache.ObtainYuvSampler(format, vk::Filter::eNearest, ColorSpace::kRec709);
    EXPECT_TRUE(default_sampler->is_immutable());
    EXPECT_EQ(default_sampler->ycbcr_conversion_create_info_for_test().components,
              vk::ComponentMapping{});
    EXPECT_EQ(++expected_cache_size, cache.size());

    auto explicit_identity_sampler = cache.ObtainYuvSampler(format, vk::Filter::eNearest,
                                                            ColorSpace::kRec709, kExplicitIdentity);
    EXPECT_EQ(default_sampler, explicit_identity_sampler);
    EXPECT_EQ(expected_cache_size, cache.size());

    auto swizzled_sampler =
        cache.ObtainYuvSampler(format, vk::Filter::eNearest, ColorSpace::kRec709, kYv12Swizzle);
    EXPECT_TRUE(swizzled_sampler->is_immutable());
    EXPECT_EQ(swizzled_sampler->ycbcr_conversion_create_info_for_test().components, kYv12Swizzle);
    EXPECT_NE(default_sampler, swizzled_sampler);
    EXPECT_EQ(++expected_cache_size, cache.size());

    auto swizzled_explicit_sampler = cache.ObtainYuvSampler(
        format, vk::Filter::eNearest, ColorSpace::kRec709, kYv12SwizzleExplicitGA);
    EXPECT_EQ(swizzled_sampler, swizzled_explicit_sampler);
    EXPECT_EQ(expected_cache_size, cache.size());

    // Varying other key fields with the same non-identity swizzle creates distinct entries.
    auto swizzled_601 =
        cache.ObtainYuvSampler(format, vk::Filter::eNearest, ColorSpace::kRec601Ntsc, kYv12Swizzle);
    EXPECT_NE(swizzled_sampler, swizzled_601);
    EXPECT_EQ(swizzled_601->ycbcr_conversion_create_info_for_test().components, kYv12Swizzle);
    EXPECT_EQ(++expected_cache_size, cache.size());

    if (SupportsLinearFilter(escher, format)) {
      auto swizzled_linear =
          cache.ObtainYuvSampler(format, vk::Filter::eLinear, ColorSpace::kRec709, kYv12Swizzle);
      EXPECT_NE(swizzled_sampler, swizzled_linear);
      EXPECT_EQ(swizzled_linear->ycbcr_conversion_create_info_for_test().components, kYv12Swizzle);
      EXPECT_EQ(++expected_cache_size, cache.size());
    }

    if (supported_formats.size() >= 2) {
      auto other_format_swizzled = cache.ObtainYuvSampler(
          supported_formats[1], vk::Filter::eNearest, ColorSpace::kRec709, kYv12Swizzle);
      EXPECT_NE(swizzled_sampler, other_format_swizzled);
      EXPECT_EQ(other_format_swizzled->ycbcr_conversion_create_info_for_test().components,
                kYv12Swizzle);
      EXPECT_EQ(++expected_cache_size, cache.size());
    }
  }

  EXPECT_VULKAN_VALIDATION_OK();
}

VK_TEST_F(SamplerCacheTest, DirectNonYuvSamplerCanonicalizesExplicitIdentity) {
  auto escher = test::GetEscher();
  const vk::ComponentMapping kExplicitIdentity{vk::ComponentSwizzle::eR, vk::ComponentSwizzle::eG,
                                               vk::ComponentSwizzle::eB, vk::ComponentSwizzle::eA};

  // Explicit `{eR, eG, eB, eA}` must canonicalize to identity before the non-YUV `FX_DCHECK`.
  auto sampler = fxl::MakeRefCounted<Sampler>(
      escher->resource_recycler(), vk::Format::eUndefined, vk::Filter::eNearest, ColorSpace::kSrgb,
      /*use_unnormalized_coordinates=*/false, kExplicitIdentity);
  ASSERT_TRUE(sampler);
  EXPECT_FALSE(sampler->is_immutable());
  EXPECT_EQ(sampler->GetExtensionData(), nullptr);

  sampler.reset();
  EXPECT_VULKAN_VALIDATION_OK();
}

VK_TEST_F(SamplerCacheTest, DirectYuvSamplerCanonicalizesComponentMapping) {
  auto escher = test::GetEscher();
  const std::vector<vk::Format> supported_formats = SupportedYuvFormats(escher);
  if (supported_formats.empty()) {
    GTEST_SKIP() << "YCbCr conversion not supported on this device.";
  }

  const vk::Format format = supported_formats[0];
  const vk::ComponentMapping kExplicitIdentity{vk::ComponentSwizzle::eR, vk::ComponentSwizzle::eG,
                                               vk::ComponentSwizzle::eB, vk::ComponentSwizzle::eA};
  const vk::ComponentMapping kYv12Swizzle{vk::ComponentSwizzle::eB, vk::ComponentSwizzle::eIdentity,
                                          vk::ComponentSwizzle::eR,
                                          vk::ComponentSwizzle::eIdentity};
  const vk::ComponentMapping kYv12SwizzleExplicitGA{
      vk::ComponentSwizzle::eB, vk::ComponentSwizzle::eG, vk::ComponentSwizzle::eR,
      vk::ComponentSwizzle::eA};

  auto identity_sampler = fxl::MakeRefCounted<Sampler>(
      escher->resource_recycler(), format, vk::Filter::eNearest, ColorSpace::kRec709,
      /*use_unnormalized_coordinates=*/false, kExplicitIdentity);
  ASSERT_TRUE(identity_sampler);
  EXPECT_TRUE(identity_sampler->is_immutable());
  EXPECT_EQ(identity_sampler->ycbcr_conversion_create_info_for_test().components,
            vk::ComponentMapping{});

  auto swizzled_sampler = fxl::MakeRefCounted<Sampler>(
      escher->resource_recycler(), format, vk::Filter::eNearest, ColorSpace::kRec709,
      /*use_unnormalized_coordinates=*/false, kYv12SwizzleExplicitGA);
  ASSERT_TRUE(swizzled_sampler);
  EXPECT_TRUE(swizzled_sampler->is_immutable());
  EXPECT_EQ(swizzled_sampler->ycbcr_conversion_create_info_for_test().components, kYv12Swizzle);

  identity_sampler.reset();
  swizzled_sampler.reset();
  EXPECT_VULKAN_VALIDATION_OK();
}

}  // namespace
