// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/lib/escher/test/vk/noop_compute_pipeline_info.h"

#include <lib/syslog/cpp/macros.h>

#include <array>
#include <cstdint>

#include "src/ui/lib/escher/impl/vulkan_utils.h"

namespace escher::test {

namespace {

// Minimal valid SPIR-V 1.0 compute shader: `layout(local_size_x = 1) in; void main() {}`.
constexpr uint32_t SpirvWord(uint32_t count, uint32_t opcode) { return (count << 16u) | opcode; }

constexpr uint32_t kOpMemoryModel = 14;
constexpr uint32_t kOpEntryPoint = 15;
constexpr uint32_t kOpExecutionMode = 16;
constexpr uint32_t kOpCapability = 17;
constexpr uint32_t kOpTypeVoid = 19;
constexpr uint32_t kOpTypeFunction = 33;
constexpr uint32_t kOpFunction = 54;
constexpr uint32_t kOpFunctionEnd = 56;
constexpr uint32_t kOpLabel = 248;
constexpr uint32_t kOpReturn = 253;

constexpr std::array<uint32_t, 35> kNoopComputeSpirv = {
    0x07230203u,
    0x00010000u,
    0u,
    5u,
    0u,
    SpirvWord(2, kOpCapability),
    1u,  // Shader
    SpirvWord(3, kOpMemoryModel),
    0u,
    1u,  // Logical, GLSL450
    SpirvWord(5, kOpEntryPoint),
    5u,
    3u,
    0x6e69616du,
    0u,  // GLCompute, %3, "main"
    SpirvWord(6, kOpExecutionMode),
    3u,
    17u,
    1u,
    1u,
    1u,  // %3, LocalSize 1 1 1
    SpirvWord(2, kOpTypeVoid),
    1u,  // %1 = void
    SpirvWord(3, kOpTypeFunction),
    2u,
    1u,  // %2 = void()
    SpirvWord(5, kOpFunction),
    1u,
    3u,
    0u,
    2u,  // %3 = fn None %2 -> %1
    SpirvWord(2, kOpLabel),
    4u,  // %4
    SpirvWord(1, kOpReturn),
    SpirvWord(1, kOpFunctionEnd),
};

}  // namespace

NoopComputePipelineInfo::NoopComputePipelineInfo(vk::Device vk_device) : vk_device_(vk_device) {
  FX_DCHECK(vk_device_);

  vk::ShaderModuleCreateInfo module_info({}, kNoopComputeSpirv.size() * sizeof(uint32_t),
                                         kNoopComputeSpirv.data());
  shader_module_ = ESCHER_CHECKED_VK_RESULT(vk_device_.createShaderModule(module_info));

  pipeline_layout_ =
      ESCHER_CHECKED_VK_RESULT(vk_device_.createPipelineLayout(vk::PipelineLayoutCreateInfo()));

  vk::PipelineShaderStageCreateInfo stage_info({}, vk::ShaderStageFlagBits::eCompute,
                                               shader_module_, "main");
  pipeline_info_ = vk::ComputePipelineCreateInfo({}, stage_info, pipeline_layout_);
}

NoopComputePipelineInfo::~NoopComputePipelineInfo() {
  vk_device_.destroyPipelineLayout(pipeline_layout_);
  vk_device_.destroyShaderModule(shader_module_);
}

}  // namespace escher::test
