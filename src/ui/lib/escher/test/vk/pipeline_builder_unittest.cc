// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/lib/escher/vk/pipeline_builder.h"

#include <lib/fit/defer.h>

#include <cstdint>
#include <vector>

#include <gtest/gtest.h>

#include "src/ui/lib/escher/defaults/default_shader_program_factory.h"
#include "src/ui/lib/escher/escher.h"
#include "src/ui/lib/escher/flatland/flatland_static_config.h"
#include "src/ui/lib/escher/test/common/gtest_escher.h"
#include "src/ui/lib/escher/test/vk/noop_compute_pipeline_info.h"
#include "src/ui/lib/escher/third_party/granite/vk/command_buffer_pipeline_state.h"
#include "src/ui/lib/escher/third_party/granite/vk/render_pass.h"
#include "src/ui/lib/escher/util/block_allocator.h"
#include "src/ui/lib/escher/vk/impl/render_pass_cache.h"
#include "src/ui/lib/escher/vk/render_pass_info.h"
#include "src/ui/lib/escher/vk/shader_program.h"
#include "src/ui/lib/escher/vk/vulkan_device_queues.h"

#include <vulkan/vulkan.hpp>

namespace escher {
namespace {

using PipelineBuilderTest = test::TestWithVkValidationLayer;

// Checks serialized `vk::PipelineCache` state before and after building a pipeline. Software and
// virtual ICDs (for example SwiftShader, Lavapipe, Goldfish) may not serialize compiled blobs into
// `vkGetPipelineCacheData()`, so comparing bytes against `initial_cache_data` is restricted to
// hardware ICDs.
void ExpectValidInProcessCacheData(vk::Device vk_device, vk::PipelineCache cache,
                                   const std::vector<uint8_t>& initial_cache_data) {
  if (test::GlobalEscherUsesSwiftShader()) {
    return;
  }
  const auto cache_data = vk_device.getPipelineCacheData(cache);
  EXPECT_EQ(cache_data.result, vk::Result::eSuccess);
  EXPECT_FALSE(cache_data.value.empty());
  if (!test::GlobalEscherUsesSoftwareGpu() && !test::GlobalEscherUsesVirtualGpu()) {
    EXPECT_NE(cache_data.value, initial_cache_data);
  }
}

VK_TEST_F(PipelineBuilderTest, DefaultConstructorCreatesAndDestroysEmptyInProcessCache) {
  Escher* escher = test::GetEscher();
  EXPECT_TRUE(escher->pipeline_builder()->cache_for_test());

  // Use a test-scoped `vk::Device` that is destroyed before `TestWithVkValidationLayer::TearDown()`
  // so Vulkan validation catches any leaked `vk::PipelineCache` handle during `vkDestroyDevice()`.
  VulkanInstancePtr instance =
      test::EscherEnvironment::GetGlobalTestEnvironment()->GetVulkanInstance();
  ASSERT_TRUE(instance);
  VulkanDeviceQueues::Params params;
  params.required_extension_names = {
      VK_KHR_MAINTENANCE1_EXTENSION_NAME,
      VK_KHR_BIND_MEMORY_2_EXTENSION_NAME,
      VK_KHR_EXTERNAL_MEMORY_EXTENSION_NAME,
  };
  params.flags = VulkanDeviceQueues::Params::kDisableQueueFilteringForPresent;
  VulkanDeviceQueuesPtr device = VulkanDeviceQueues::New(instance, params);
  ASSERT_TRUE(device);

  // Constructing and immediately destroying a single-argument `PipelineBuilder` without building
  // any pipelines (as happens when callers replace `Escher`'s default builder via
  // `set_pipeline_builder()`) must create and cleanly destroy a valid `vk::PipelineCache`.
  {
    PipelineBuilder builder(device->vk_device());
    EXPECT_TRUE(builder.cache_for_test());
    EXPECT_FALSE(builder.has_pending_pipeline_cache_data());
    builder.MaybeStorePipelineCacheData();
    EXPECT_FALSE(builder.has_pending_pipeline_cache_data());
  }

  device = nullptr;
}

VK_TEST_F(PipelineBuilderTest, InProcessCacheBuildsComputePipelineWithoutPersistence) {
  Escher* escher = test::GetEscher();
  const vk::Device vk_device = escher->vk_device();
  const test::NoopComputePipelineInfo compute_pipeline(vk_device);

  PipelineBuilder builder(vk_device);
  ASSERT_TRUE(builder.cache_for_test());
  EXPECT_FALSE(builder.has_pending_pipeline_cache_data());

  std::vector<uint8_t> initial_cache_data;
  if (!test::GlobalEscherUsesSwiftShader()) {
    auto initial_result = vk_device.getPipelineCacheData(builder.cache_for_test());
    EXPECT_EQ(initial_result.result, vk::Result::eSuccess);
    initial_cache_data = std::move(initial_result.value);
  }

  vk::Pipeline pipeline =
      builder.BuildComputePipeline(compute_pipeline.create_info(), /*do_logging=*/false);
  auto destroy_pipeline = fit::defer([&] { vk_device.destroyPipeline(pipeline); });
  ASSERT_TRUE(pipeline);

  EXPECT_FALSE(builder.has_pending_pipeline_cache_data());
  builder.MaybeStorePipelineCacheData();
  EXPECT_FALSE(builder.has_pending_pipeline_cache_data());
  ExpectValidInProcessCacheData(vk_device, builder.cache_for_test(), initial_cache_data);
}

VK_TEST_F(PipelineBuilderTest, InProcessCacheBuildsGraphicsPipelineWithoutPersistence) {
  Escher* escher = test::GetEscher();
  const vk::Device vk_device = escher->vk_device();

  const auto depth_format_result = escher->device()->caps().GetMatchingDepthStencilFormat();
  ASSERT_VK_SUCCESS(depth_format_result.result);

  RenderPassInfo render_pass_info;
  RenderPassInfo::InitRenderPassInfo(
      &render_pass_info,
      RenderPassInfo::AttachmentInfo{
          .format = vk::Format::eB8G8R8A8Unorm,
          .swapchain_layout = vk::ImageLayout::eColorAttachmentOptimal,
          .sample_count = 1,
          .is_transient = false,
      },
      depth_format_result.value, /*msaa_format=*/vk::Format::eUndefined, /*sample_count=*/1,
      /*use_transient_depth_and_msaa=*/false);
  impl::RenderPassPtr render_pass = escher->render_pass_cache()->ObtainRenderPass(
      render_pass_info, /*allow_render_pass_creation=*/true);
  ASSERT_TRUE(render_pass);

  ShaderProgramPtr program = escher->shader_program_factory()->GetProgram(kFlatlandStandardProgram);
  ASSERT_TRUE(program);
  PipelineLayoutPtr layout =
      program->ObtainPipelineLayout(escher->pipeline_layout_cache(), /*immutable_sampler=*/nullptr);
  ASSERT_TRUE(layout);

  PipelineBuilder builder(vk_device);
  ASSERT_TRUE(builder.cache_for_test());
  EXPECT_FALSE(builder.has_pending_pipeline_cache_data());

  CommandBufferPipelineState cbps(builder.GetWeakPtr());
  cbps.set_render_pass(render_pass.get());
  cbps.SetToDefaultState(CommandBufferPipelineState::DefaultState::kOpaque);
  cbps.SetDepthTestAndWrite(/*depth_test=*/true, /*depth_write=*/true);

  BlockAllocator allocator(128);
  vk::GraphicsPipelineCreateInfo* create_info =
      cbps.InitGraphicsPipelineCreateInfo(&allocator, layout.get(), program.get());
  ASSERT_TRUE(create_info);

  std::vector<uint8_t> initial_cache_data;
  if (!test::GlobalEscherUsesSwiftShader()) {
    auto initial_result = vk_device.getPipelineCacheData(builder.cache_for_test());
    EXPECT_EQ(initial_result.result, vk::Result::eSuccess);
    initial_cache_data = std::move(initial_result.value);
  }

  vk::Pipeline pipeline = builder.BuildGraphicsPipeline(*create_info, /*do_logging=*/false);
  auto destroy_pipeline = fit::defer([&] { vk_device.destroyPipeline(pipeline); });
  ASSERT_TRUE(pipeline);

  EXPECT_FALSE(builder.has_pending_pipeline_cache_data());
  builder.MaybeStorePipelineCacheData();
  EXPECT_FALSE(builder.has_pending_pipeline_cache_data());
  ExpectValidInProcessCacheData(vk_device, builder.cache_for_test(), initial_cache_data);

  cbps.set_render_pass(nullptr);
  render_pass = nullptr;
  EXPECT_TRUE(escher->Cleanup());
}

}  // namespace
}  // namespace escher
