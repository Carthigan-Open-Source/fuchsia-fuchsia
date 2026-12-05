// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_LIB_ESCHER_TEST_COMMON_VK_RENDER_PASS_TEST_UTILS_H_
#define SRC_UI_LIB_ESCHER_TEST_COMMON_VK_RENDER_PASS_TEST_UTILS_H_

#include <cstdint>

#include "src/ui/lib/escher/third_party/granite/vk/render_pass.h"

#include <vulkan/vulkan.hpp>

namespace escher::test {

// Returns the first dependency from `src_subpass` to `dst_subpass` in `create_info` whose
// `dstStageMask` contains all of `dst_stages`, or nullptr if there is none.
inline const vk::SubpassDependency* FindSubpassDependency(
    const escher::impl::RenderPass::CreateInfo& create_info, uint32_t src_subpass,
    uint32_t dst_subpass, vk::PipelineStageFlags dst_stages = vk::PipelineStageFlags()) {
  for (const vk::SubpassDependency& dependency : create_info.dependencies) {
    if (dependency.srcSubpass == src_subpass && dependency.dstSubpass == dst_subpass &&
        (dependency.dstStageMask & dst_stages) == dst_stages) {
      return &dependency;
    }
  }
  return nullptr;
}

template <typename BitType>
bool ContainsAll(vk::Flags<BitType> mask, vk::Flags<BitType> bits) {
  return (mask & bits) == bits;
}

}  // namespace escher::test

#endif  // SRC_UI_LIB_ESCHER_TEST_COMMON_VK_RENDER_PASS_TEST_UTILS_H_
