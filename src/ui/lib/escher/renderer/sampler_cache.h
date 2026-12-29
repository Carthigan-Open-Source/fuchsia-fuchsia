// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_LIB_ESCHER_RENDERER_SAMPLER_CACHE_H_
#define SRC_UI_LIB_ESCHER_RENDERER_SAMPLER_CACHE_H_

#include <mutex>

#include "src/lib/fxl/synchronization/thread_annotations.h"
#include "src/ui/lib/escher/resources/resource_recycler.h"
#include "src/ui/lib/escher/vk/color_space.h"
#include "src/ui/lib/escher/vk/sampler.h"

namespace escher {

// SamplerCache lazily creates and caches Samplers upon demand.  These samplers are never released.
class SamplerCache final {
 public:
  explicit SamplerCache(fxl::WeakPtr<ResourceRecycler> resource_recycler);

  SamplerPtr ObtainSampler(vk::Filter filter, bool use_unnormalized_coordinates = false);

  // Returns a cached immutable YCbCr sampler for a device-supported YUV `format`
  // (`image_utils::IsYuvFormat(format)` and `impl::IsYuvConversionSupported()`). Always uses
  // normalized coordinates (`use_unnormalized_coordinates` is omitted because Vulkan forbids
  // unnormalized coordinates with YCbCr conversion). `ycbcr_components` sets
  // `vk::SamplerYcbcrConversionCreateInfo::components`; explicit per-channel identity values
  // (`eR`/`eG`/`eB`/`eA`) canonicalize to `eIdentity` before cache lookup.
  SamplerPtr ObtainYuvSampler(vk::Format format, vk::Filter filter, ColorSpace color_space,
                              vk::ComponentMapping ycbcr_components = {});

  // Return the number of samplers in the cache.
  size_t size() const {
    std::lock_guard<std::mutex> lock(mutex_);
    return samplers_.size();
  }

 private:
  struct Key {
    vk::Format format;
    vk::Filter filter;
    ColorSpace color_space;
    bool use_unnormalized_coordinates;
    vk::ComponentMapping ycbcr_components;

    // Key equality and hashing, for storage in `samplers_`.
    bool operator==(const Key& other) const;
    struct Hash {
      size_t operator()(const Key& key) const;
    };
  };

  SamplerPtr ObtainSampler(const Key& key);

  std::unordered_map<Key, SamplerPtr, Key::Hash> samplers_ FXL_GUARDED_BY(mutex_);

  fxl::WeakPtr<ResourceRecycler> resource_recycler_;

  mutable std::mutex mutex_;
};

}  // namespace escher

#endif  // SRC_UI_LIB_ESCHER_RENDERER_SAMPLER_CACHE_H_
