// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_LIB_ESCHER_TEST_VK_NOOP_COMPUTE_PIPELINE_INFO_H_
#define SRC_UI_LIB_ESCHER_TEST_VK_NOOP_COMPUTE_PIPELINE_INFO_H_

#include <vulkan/vulkan.hpp>

namespace escher::test {

// RAII helper that owns a minimal no-op SPIR-V compute `vk::ShaderModule` and empty
// `vk::PipelineLayout` and exposes a `vk::ComputePipelineCreateInfo` referencing them.
//
// The owning `vk::Device` must outlive this helper, and `create_info()` is valid only while this
// helper is alive.
class NoopComputePipelineInfo {
 public:
  explicit NoopComputePipelineInfo(vk::Device vk_device);
  ~NoopComputePipelineInfo();

  NoopComputePipelineInfo(const NoopComputePipelineInfo&) = delete;
  NoopComputePipelineInfo& operator=(const NoopComputePipelineInfo&) = delete;

  const vk::ComputePipelineCreateInfo& create_info() const { return pipeline_info_; }

 private:
  vk::Device vk_device_;
  vk::ShaderModule shader_module_;
  vk::PipelineLayout pipeline_layout_;
  vk::ComputePipelineCreateInfo pipeline_info_;
};

}  // namespace escher::test

#endif  // SRC_UI_LIB_ESCHER_TEST_VK_NOOP_COMPUTE_PIPELINE_INFO_H_
