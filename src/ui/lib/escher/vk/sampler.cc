// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/lib/escher/vk/sampler.h"

#include <zircon/compiler.h>

#include <algorithm>

#include "src/ui/lib/escher/impl/vulkan_utils.h"
#include "src/ui/lib/escher/resources/resource_recycler.h"
#include "src/ui/lib/escher/util/image_utils.h"
#include "src/ui/lib/escher/util/trace_macros.h"
#include "src/ui/lib/escher/vk/color_space.h"

#include <vulkan/vulkan.hpp>

namespace escher {

namespace {

vk::SamplerYcbcrModelConversion GetYcbcrModelForColorSpace(ColorSpace color_space) {
  switch (color_space) {
    case ColorSpace::kSrgb:
      return vk::SamplerYcbcrModelConversion::eRgbIdentity;

    case ColorSpace::kRec601Ntsc:
    case ColorSpace::kRec601NtscFullRange:
    case ColorSpace::kRec601Pal:
    case ColorSpace::kRec601PalFullRange:
      return vk::SamplerYcbcrModelConversion::eYcbcr601;

    case ColorSpace::kRec709:
      return vk::SamplerYcbcrModelConversion::eYcbcr709;

    case ColorSpace::kRec2020:
    case ColorSpace::kRec2100:
      return vk::SamplerYcbcrModelConversion::eYcbcr2020;

    case ColorSpace::kInvalid:
    case ColorSpace::kPassThrough:
    case ColorSpace::kDoNotCare:
      FX_NOTREACHED() << "Invalid Color space";
      return vk::SamplerYcbcrModelConversion::eYcbcrIdentity;
  }
  __UNREACHABLE;
  return vk::SamplerYcbcrModelConversion::eYcbcrIdentity;
}

vk::SamplerYcbcrRange GetYcbcrRangeForColorSpace(ColorSpace color_space) {
  switch (color_space) {
    case ColorSpace::kRec601Ntsc:
    case ColorSpace::kRec601Pal:
    case ColorSpace::kRec709:
    case ColorSpace::kRec2020:
    case ColorSpace::kRec2100:
      return vk::SamplerYcbcrRange::eItuNarrow;

    case ColorSpace::kSrgb:
    case ColorSpace::kRec601NtscFullRange:
    case ColorSpace::kRec601PalFullRange:
      return vk::SamplerYcbcrRange::eItuFull;

    case ColorSpace::kInvalid:
    case ColorSpace::kPassThrough:
    case ColorSpace::kDoNotCare:
      FX_NOTREACHED() << "Invalid Color space";
      return vk::SamplerYcbcrRange::eItuNarrow;
  }
  __UNREACHABLE;
  return vk::SamplerYcbcrRange::eItuNarrow;
}

}  // namespace

const ResourceTypeInfo Sampler::kTypeInfo("Sampler", ResourceType::kResource,
                                          ResourceType::kSampler);

Sampler::Sampler(ResourceRecycler* resource_recycler, vk::Format format, vk::Filter filter,
                 ColorSpace color_space, bool use_unnormalized_coordinates,
                 vk::ComponentMapping ycbcr_components)
    : Resource(resource_recycler), is_immutable_(false) {
  auto device = resource_recycler->vulkan_context().device;
  const vk::ComponentMapping canonical_components =
      impl::CanonicalizeComponentMapping(ycbcr_components);

  // TODO(https://fxbug.dev/42098808): eG8B8R82Plane420Unorm/eG8B8G8R8422Unorm is not enough to
  // assume NV12, but they're currently the only formats we support at the sampler level.
  if (image_utils::IsYuvFormat(format)) {
    FX_DCHECK(resource_recycler->caps().allow_ycbcr);
    FX_DCHECK(!use_unnormalized_coordinates);

    // Check chroma filter support.
    auto physical_device = resource_recycler->vulkan_context().physical_device;
    vk::FormatProperties format_properties;
    {
      TRACE_DURATION("gfx", "vkGetPhysicalDeviceFormatProperties");
      format_properties = physical_device.getFormatProperties(format);
    }

    ycbcr_conversion_create_info_.pNext = nullptr;
    ycbcr_conversion_create_info_.format = format;
    ycbcr_conversion_create_info_.ycbcrModel = GetYcbcrModelForColorSpace(color_space);
    ycbcr_conversion_create_info_.ycbcrRange = GetYcbcrRangeForColorSpace(color_space);
    ycbcr_conversion_create_info_.components = canonical_components;
    if (format_properties.optimalTilingFeatures &
        vk::FormatFeatureFlagBits::eCositedChromaSamples) {
      ycbcr_conversion_create_info_.xChromaOffset = vk::ChromaLocation::eCositedEven;
      ycbcr_conversion_create_info_.yChromaOffset = vk::ChromaLocation::eCositedEven;
    } else if (format_properties.optimalTilingFeatures &
               vk::FormatFeatureFlagBits::eMidpointChromaSamples) {
      ycbcr_conversion_create_info_.xChromaOffset = vk::ChromaLocation::eMidpoint;
      ycbcr_conversion_create_info_.yChromaOffset = vk::ChromaLocation::eMidpoint;
    } else {
      FX_LOGS(ERROR) << "The potential features of format [" << vk::to_string(format) << "] don't "
                     << "support eCositedChromaSamples or eMidpointChromaSamples!";
      FX_NOTREACHED();
    }

    // If the chroma filter is not supported by the device, we would like to
    // make it fall back to eNearest for YUV images.
    if (filter == vk::Filter::eLinear &&
        !(format_properties.optimalTilingFeatures &
          vk::FormatFeatureFlagBits::eSampledImageYcbcrConversionLinearFilter)) {
      FX_LOGS(INFO) << "The Vulkan physical device doesn't support linear filter on YCbCr images. "
                    << "Set YCbCr chroma filter to eNearest as a fallback.";
      ycbcr_conversion_create_info_.chromaFilter = vk::Filter::eNearest;
      // We would like to keep the choice of filter in VkSamplerCreateInfo for
      // non-YUV images if it is supported by the device, otherwise we also make
      // it fall back to eNearest.
      if (!(format_properties.optimalTilingFeatures &
            vk::FormatFeatureFlagBits::eSampledImageYcbcrConversionSeparateReconstructionFilter)) {
        FX_LOGS(INFO) << "The Vulkan physical device cannot use separated reconstruction filters "
                      << "for non-YUV images. Set non-YUV filters to eNearest.";
        filter = vk::Filter::eNearest;
      }
    } else {
      ycbcr_conversion_create_info_.chromaFilter = filter;
    }
    ycbcr_conversion_create_info_.forceExplicitReconstruction = VK_FALSE;

    {
      TRACE_DURATION("gfx", "vkCreateSamplerYcbcrConversionKHR");
      ycbcr_conversion_ = ESCHER_CHECKED_VK_RESULT(device.createSamplerYcbcrConversionKHR(
          ycbcr_conversion_create_info_, nullptr, resource_recycler->vulkan_context().loader));
    }

    // Take the max across optimal and linear tiling so the descriptor pool covers both, and
    // include the device-wide maintenance6 upper bound when active because Vulkan validation layers
    // scale immutable YCbCr bindings by `maxCombinedImageSamplerDescriptorCount` rather than the
    // per-format count.
    combined_image_sampler_descriptor_count_ =
        std::max(combined_image_sampler_descriptor_count_,
                 resource_recycler->caps().max_combined_image_sampler_descriptor_count);
    for (vk::ImageTiling tiling : {vk::ImageTiling::eOptimal, vk::ImageTiling::eLinear}) {
      vk::PhysicalDeviceImageFormatInfo2 format_info;
      format_info.format = format;
      format_info.type = vk::ImageType::e2D;
      format_info.tiling = tiling;
      format_info.usage = vk::ImageUsageFlagBits::eSampled;
      vk::StructureChain<vk::ImageFormatProperties2,
                         vk::SamplerYcbcrConversionImageFormatProperties>
          image_format_properties;
      vk::Result result;
      {
        TRACE_DURATION("gfx", "vkGetPhysicalDeviceImageFormatProperties2KHR");
        result = physical_device.getImageFormatProperties2KHR(
            &format_info, &image_format_properties.get<vk::ImageFormatProperties2>(),
            resource_recycler->vulkan_context().loader);
      }
      if (result == vk::Result::eSuccess) {
        combined_image_sampler_descriptor_count_ =
            std::max(combined_image_sampler_descriptor_count_,
                     image_format_properties.get<vk::SamplerYcbcrConversionImageFormatProperties>()
                         .combinedImageSamplerDescriptorCount);
      }
    }

    is_immutable_ = true;
  } else {
    FX_DCHECK(canonical_components == vk::ComponentMapping{});
  }

  vk::SamplerCreateInfo sampler_info;
  sampler_info.pNext = GetExtensionData();
  sampler_info.magFilter = filter;
  sampler_info.minFilter = filter;

  sampler_info.anisotropyEnable = false;
  sampler_info.maxAnisotropy = 1.0;
  sampler_info.unnormalizedCoordinates = use_unnormalized_coordinates;
  sampler_info.compareEnable = VK_FALSE;
  sampler_info.compareOp = vk::CompareOp::eAlways;
  sampler_info.mipLodBias = 0.0f;
  sampler_info.minLod = 0.0f;
  sampler_info.maxLod = 0.0f;
  if (use_unnormalized_coordinates) {
    sampler_info.mipmapMode = vk::SamplerMipmapMode::eNearest;
  } else {
    sampler_info.mipmapMode = vk::SamplerMipmapMode::eLinear;
  }
  sampler_info.addressModeU = vk::SamplerAddressMode::eClampToEdge;
  sampler_info.addressModeV = vk::SamplerAddressMode::eClampToEdge;
  sampler_info.addressModeW = vk::SamplerAddressMode::eClampToEdge;

  {
    TRACE_DURATION("gfx", "vkCreateSampler");
    sampler_ = ESCHER_CHECKED_VK_RESULT(vk_device().createSampler(sampler_info));
  }
  FX_CHECK(sampler_);
}

Sampler::~Sampler() {
  // All VkSampler and VkImageView objects created using a VkSamplerYcbcrConversion
  // must be destroyed prior to destroying the conversion.
  {
    TRACE_DURATION("gfx", "vkDestroySampler");
    vk_device().destroySampler(sampler_);
  }
  if (is_immutable_) {
    TRACE_DURATION("gfx", "vkDestroySamplerYcbcrConversionKHR");
    vk_device().destroySamplerYcbcrConversionKHR(ycbcr_conversion_.conversion, nullptr,
                                                 vulkan_context().loader);
  }
}

}  // namespace escher
