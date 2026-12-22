// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_LIB_ESCHER_VK_IMPL_DESCRIPTOR_SET_ALLOCATOR_H_
#define SRC_UI_LIB_ESCHER_VK_IMPL_DESCRIPTOR_SET_ALLOCATOR_H_

#include <cstddef>
#include <cstdint>
#include <map>
#include <vector>

#include "src/ui/lib/escher/forward_declarations.h"
#include "src/ui/lib/escher/third_party/granite/vk/descriptor_set_layout.h"
#include "src/ui/lib/escher/util/hash_cache.h"
#include "src/ui/lib/escher/vk/sampler.h"

#include <vulkan/vulkan.hpp>

namespace escher {
namespace impl {

// `DescriptorSetAllocator` wraps `HashCache` to provide a frame-based cache for
// Vulkan descriptor sets.  The eviction semantics are the same as a `HashCache`
// with `FramesUntilEviction == 4`, gated on GPU completion of the referencing
// command buffer sequence number.
class DescriptorSetAllocator {
 public:
  // Maximum number of `ObjectPool` blocks (64 + 128 + 256 + 512 = 960 sets) to
  // allocate while unretired descriptor sets from >4 frames ago are still in
  // flight on the GPU before waiting on the oldest pending command buffer.
  static constexpr size_t kMaxPoolBlocksBeforeWait = 4;

  DescriptorSetAllocator(vk::Device device, DescriptorSetLayout layout, EscherWeakPtr escher,
                         const SamplerPtr& immutable_sampler = nullptr);

  void BeginFrame(uint64_t last_finished_sequence_number) {
    cache_.BeginFrame(last_finished_sequence_number);
  }
  // Immediately frees every descriptor set, including sets still referenced by
  // in-flight command buffers, so callers must ensure that GPU work using them
  // has completed first.
  void Clear() { cache_.Clear(); }

  // Get the descriptor set corresponding to the hashed value, recording that
  // it is referenced by `sequence_number`.  The second element of the pair is
  // true if the descriptor set already contains valid data, and false if new
  // descriptor values must be written.
  std::pair<vk::DescriptorSet, bool> Get(Hash hash, uint64_t sequence_number) {
    // TODO(https://fxbug.dev/42151047): track cache hit/miss rates.
    auto pair = cache_.Obtain(hash, sequence_number, [this] { ReclaimUnretiredSets(); });
    return std::make_pair(pair.first->set, pair.second);
  }

  const DescriptorSetLayout& layout() const { return cache_.object_pool().policy().layout(); }

  vk::DescriptorSetLayout vk_layout() const { return cache_.object_pool().policy().vk_layout(); }

  size_t cache_hits() const { return cache_.cache_hits(); }
  size_t cache_misses() const { return cache_.cache_misses(); }
  size_t num_pool_blocks() const { return cache_.object_pool().num_blocks(); }

  // Scales `pool_sizes` for a pool holding `num_objects` descriptor sets and returns a
  // `vk::DescriptorPoolCreateInfo` referencing `pool_sizes` (which must outlive the returned
  // info). Only `vk::DescriptorType::eCombinedImageSampler` entries are scaled by
  // `combined_image_sampler_multiplier`; `maxSets` stays `num_objects`.
  static vk::DescriptorPoolCreateInfo BuildDescriptorPoolCreateInfo(
      size_t num_objects, uint32_t combined_image_sampler_multiplier,
      std::vector<vk::DescriptorPoolSize>* pool_sizes);

 private:
  void ReclaimUnretiredSets();

  // Items stored in `cache_`.
  struct CacheItem : public HashCacheItem<CacheItem> {
    vk::DescriptorSet set;
  };

  // Allocates blocks of vk::DescriptorSets, rather than allocating one at a
  // time. Each block is associated with a separate vk::DescriptorPool.
  class PoolPolicy {
   public:
    PoolPolicy(vk::Device device, DescriptorSetLayout layout, const SamplerPtr& immutable_sampler);
    ~PoolPolicy();

    void InitializePoolObjectBlock(CacheItem* objects, size_t block_index, size_t num_objects);

    void DestroyPoolObjectBlock(CacheItem* objects, size_t block_index, size_t num_objects);

    inline void InitializePoolObject(CacheItem* ptr) {}
    inline void DestroyPoolObject(CacheItem* ptr) {}

    vk::Device vk_device() const { return vk_device_; }
    vk::DescriptorSetLayout vk_layout() const { return vk_layout_; }
    const DescriptorSetLayout& layout() const { return layout_; }

   private:
    // Helpers for InitializePoolObjectBlock().
    vk::DescriptorPool CreatePool(size_t block_index, size_t num_objects);
    void AllocateDescriptorSetBlock(vk::DescriptorPool pool, CacheItem* objects,
                                    size_t num_objects);

    vk::Device vk_device_;
    vk::DescriptorSetLayout vk_layout_;
    DescriptorSetLayout layout_;

    std::vector<vk::DescriptorPoolSize> pool_sizes_;
    std::map<size_t, vk::DescriptorPool> pools_;

    SamplerPtr immutable_sampler_;
  };

  // If this template is changed to have a non-default FramesUntilEviction
  // value, be sure to change all other HashCaches used by the Frame class.
  HashCache<CacheItem, PoolPolicy> cache_;
  EscherWeakPtr escher_;
};

typedef std::shared_ptr<DescriptorSetAllocator> DescriptorSetAllocatorPtr;

}  // namespace impl
}  // namespace escher

#endif  // SRC_UI_LIB_ESCHER_VK_IMPL_DESCRIPTOR_SET_ALLOCATOR_H_
