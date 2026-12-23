// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/utils/shader_warmup.h"

#include <fidl/fuchsia.images2/cpp/fidl.h>

#include <array>

#include "src/ui/lib/escher/escher.h"
#include "src/ui/lib/escher/impl/vulkan_utils.h"
#include "src/ui/lib/escher/renderer/sampler_cache.h"
#include "src/ui/scenic/lib/flatland/image_formats.h"

namespace utils {

// Helper for ImmutableSamplersForShaderWarmup().
static bool FilterSupportsOptimalTilingForFormat(vk::PhysicalDevice physical_device,
                                                 vk::Filter filter, vk::Format format) {
  vk::FormatFeatureFlagBits feature_flag;
  switch (filter) {
    case vk::Filter::eNearest:
      // eNearest filtering doesn't require a specific feature flag.
      return true;
    case vk::Filter::eLinear:
      feature_flag = vk::FormatFeatureFlagBits::eSampledImageFilterLinear;
      break;
    case vk::Filter::eCubicEXT:
      // eCubicEXT and eCubicIMG are the same (and have the same value).
      static_assert(vk::Filter::eCubicEXT == vk::Filter::eCubicIMG, "");
      feature_flag = vk::FormatFeatureFlagBits::eSampledImageFilterCubicEXT;
      break;
  }
  bool has_support = static_cast<bool>(
      physical_device.getFormatProperties(format).optimalTilingFeatures & feature_flag);

  if (!has_support) {
    FX_LOGS(WARNING) << "Optimal tiling not supported for format=" << vk::to_string(format)
                     << " filter=" << vk::to_string(filter)
                     << ".  Skipping creating immutable sampler.";
  }
  return has_support;
}

std::vector<escher::SamplerPtr> ImmutableSamplersForShaderWarmup(escher::EscherWeakPtr escher,
                                                                 vk::Filter filter) {
  if (!escher->allow_ycbcr()) {
    return {};
  }

  // Generate the list of immutable samplers for all of the YUV types that we expect to see.
  // For `YV12`, a Vulkan ICD may either swap plane offsets internally (returning an identity
  // `samplerYcbcrConversionComponents`, already warmed by `I420`) or swap `r` and `b` via the
  // YCbCr sampler conversion. Prewarm the `r`/`b`-swapped sampler here so neither ICD behavior
  // triggers lazy pipeline creation on the first `YV12` frame.
  constexpr vk::ComponentMapping kYv12ComponentMapping{
      vk::ComponentSwizzle::eB, vk::ComponentSwizzle::eIdentity, vk::ComponentSwizzle::eR,
      vk::ComponentSwizzle::eIdentity};
  constexpr std::array<escher::ColorSpace, 2> kColorSpaces = {
      escher::ColorSpace::kRec709,
      escher::ColorSpace::kRec601Ntsc,
  };
  const auto yuv_formats = flatland::SupportedClientYuvImageFormats();
  std::vector<escher::SamplerPtr> immutable_samplers;
  immutable_samplers.reserve(yuv_formats.size() * kColorSpaces.size());

  const auto vk_physical_device = escher->vk_physical_device();
  for (const auto& fmt : yuv_formats) {
    if (!escher::impl::IsYuvConversionSupported(vk_physical_device, fmt.vk_format)) {
      FX_LOGS(WARNING) << "YUV conversion not supported for format=" << vk::to_string(fmt.vk_format)
                       << ".  Skipping creating immutable sampler.";
      continue;
    }
    if (!FilterSupportsOptimalTilingForFormat(vk_physical_device, filter, fmt.vk_format)) {
      continue;
    }
    const vk::ComponentMapping components =
        fmt.sysmem_pixel_format == fuchsia_images2::PixelFormat::kYv12 ? kYv12ComponentMapping
                                                                       : vk::ComponentMapping{};
    for (auto color_space : kColorSpaces) {
      immutable_samplers.push_back(escher->sampler_cache()->ObtainYuvSampler(
          fmt.vk_format, filter, color_space, components));
    }
  }

  return immutable_samplers;
}

}  // namespace utils
