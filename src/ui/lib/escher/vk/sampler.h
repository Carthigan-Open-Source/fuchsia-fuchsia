// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_LIB_ESCHER_VK_SAMPLER_H_
#define SRC_UI_LIB_ESCHER_VK_SAMPLER_H_

#include <lib/syslog/cpp/macros.h>

#include <cstdint>

#include "src/ui/lib/escher/forward_declarations.h"
#include "src/ui/lib/escher/resources/resource.h"
#include "src/ui/lib/escher/vk/color_space.h"

namespace escher {

// Wraps a `vk::Sampler` object, and exposes the extension data used to construct
// it, so that the same extension data can be used in other contexts (e.g., when
// creating `vk::ImageView` objects).
class Sampler : public Resource {
 public:
  static const ResourceTypeInfo kTypeInfo;
  const ResourceTypeInfo& type_info() const override { return kTypeInfo; }

  // For YUV formats, `use_unnormalized_coordinates` must be `false` (enforced via debug
  // `FX_DCHECK`), and `ycbcr_components` sets `vk::SamplerYcbcrConversionCreateInfo::components`
  // (for example, swapping `r` and `b` for YV12 when reported by
  // `VkBufferCollectionPropertiesFUCHSIA::samplerYcbcrConversionComponents`). Explicit per-channel
  // identity values (`eR`/`eG`/`eB`/`eA`) canonicalize to `eIdentity`, so explicit identity
  // mappings are valid on both YUV and non-YUV paths. Non-YUV formats must pass an identity
  // mapping (enforced via debug `FX_DCHECK`).
  Sampler(ResourceRecycler* resource_recycler, vk::Format format, vk::Filter filter,
          ColorSpace color_space, bool use_unnormalized_coordinates = false,
          vk::ComponentMapping ycbcr_components = {});
  ~Sampler() override;

  const vk::Sampler& vk() const { return sampler_; }

  // If this sampler is immutable, it can only be used with a descriptor
  // set/pipeline that has been pre-configured with this sampler.
  bool is_immutable() const { return is_immutable_; }

  // Minimum number of `VK_DESCRIPTOR_TYPE_COMBINED_IMAGE_SAMPLER` descriptors to reserve per
  // binding when this sampler is bound as an immutable sampler. Returns 1 for non-YCbCr samplers;
  // for YCbCr samplers, returns the max of `combinedImageSamplerDescriptorCount` across optimal
  // and linear tiling (and `maxCombinedImageSamplerDescriptorCount` when `VK_KHR_maintenance6` /
  // Vulkan 1.4 is active).
  uint32_t combined_image_sampler_descriptor_count() const {
    return combined_image_sampler_descriptor_count_;
  }

  // If this sampler has extension data, then any ImageViews that use this
  // sampler must be initialized with the same extension data.
  void* GetExtensionData() { return is_immutable_ ? &ycbcr_conversion_ : nullptr; }

  // The `vk::SamplerYcbcrConversionCreateInfo` passed to `vkCreateSamplerYcbcrConversionKHR()`
  // when `is_immutable()` is true. Kept so tests can verify the exact conversion parameters;
  // samplers are created once per `SamplerCache` miss, so storing it adds no per-frame work.
  const vk::SamplerYcbcrConversionCreateInfo& ycbcr_conversion_create_info_for_test() const {
    FX_DCHECK(is_immutable_);
    return ycbcr_conversion_create_info_;
  }

 private:
  vk::Sampler sampler_;
  vk::SamplerYcbcrConversionCreateInfo ycbcr_conversion_create_info_;
  vk::SamplerYcbcrConversionInfo ycbcr_conversion_;
  uint32_t combined_image_sampler_descriptor_count_ = 1;
  bool is_immutable_;

  FXL_DISALLOW_COPY_AND_ASSIGN(Sampler);
};

typedef fxl::RefPtr<Sampler> SamplerPtr;

}  // namespace escher

#endif  // SRC_UI_LIB_ESCHER_VK_SAMPLER_H_
