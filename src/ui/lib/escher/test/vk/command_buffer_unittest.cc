// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/lib/escher/vk/command_buffer.h"

#include <lib/fit/defer.h>

#include <array>
#include <atomic>
#include <cstdint>
#include <memory>
#include <thread>
#include <vector>

#include "src/ui/lib/escher/escher.h"
#include "src/ui/lib/escher/impl/command_buffer_pool.h"
#include "src/ui/lib/escher/impl/vulkan_utils.h"
#include "src/ui/lib/escher/renderer/buffer_cache.h"
#include "src/ui/lib/escher/renderer/frame.h"
#include "src/ui/lib/escher/resources/resource.h"
#include "src/ui/lib/escher/resources/resource_recycler.h"
#include "src/ui/lib/escher/test/common/gtest_escher.h"
#include "src/ui/lib/escher/test/vk/vulkan_tester.h"
#include "src/ui/lib/escher/third_party/granite/vk/render_pass.h"
#include "src/ui/lib/escher/vk/buffer.h"
#include "src/ui/lib/escher/vk/impl/framebuffer.h"
#include "src/ui/lib/escher/vk/impl/render_pass_cache.h"
#include "src/ui/lib/escher/vk/pipeline_builder.h"
#include "src/ui/lib/escher/vk/render_pass_info.h"
#include "src/ui/lib/escher/vk/texture.h"

#ifdef __Fuchsia__
#include <lib/zx/event.h>

#include "src/ui/lib/escher/impl/semaphore_pool.h"
#include "src/ui/lib/escher/util/fuchsia_utils.h"
#endif

namespace {
using namespace escher;

class CommandBufferTest : public ::testing::Test, public VulkanTester {
  void SetUp() override { EXPECT_TRUE(test::GetEscher()->Cleanup()); }

  void TearDown() override {
    auto escher = test::GetEscher();
    EXPECT_VK_SUCCESS(escher->vk_device().waitIdle());
    EXPECT_TRUE(escher->Cleanup());
  }
};

// Smoke-test for getting/clearing dirtiness of CommandBuffer state,
// specifically:
// - a newly-created CommandBuffer initially has all dirty bits set.
// - GetAndClearDirty() both obtains the right values, and doesn't stomp other
//   values as it clears the previously-dirty ones.
//
// TODO(https://fxbug.dev/42151125): this could be extended to test the following:
// - that various state-setters (e.g. SetCullMode()) dirty the correct bits
// - that GetAndClearDirty() can be used for multiple bits simultaneously.
VK_TEST_F(CommandBufferTest, Dirtyness) {
  auto escher = test::GetEscher();
  auto cb = CommandBuffer::NewForGraphics(escher, false);

  EXPECT_EQ(GetDirty(cb, DirtyBits::kDirtyStaticStateBit), DirtyBits::kDirtyStaticStateBit);
  EXPECT_EQ(GetDirty(cb, DirtyBits::kDirtyPipelineBit), DirtyBits::kDirtyPipelineBit);
  EXPECT_EQ(GetDirty(cb, DirtyBits::kDirtyViewportBit), DirtyBits::kDirtyViewportBit);
  EXPECT_EQ(GetDirty(cb, DirtyBits::kDirtyScissorBit), DirtyBits::kDirtyScissorBit);
  EXPECT_EQ(GetDirty(cb, DirtyBits::kDirtyDepthBiasBit), DirtyBits::kDirtyDepthBiasBit);
  EXPECT_EQ(GetDirty(cb, DirtyBits::kDirtyStencilMasksAndReferenceBit),
            DirtyBits::kDirtyStencilMasksAndReferenceBit);
  EXPECT_EQ(GetDirty(cb, DirtyBits::kDirtyStaticVertexBit), DirtyBits::kDirtyStaticVertexBit);
  EXPECT_EQ(GetDirty(cb, DirtyBits::kDirtyPushConstantsBit), DirtyBits::kDirtyPushConstantsBit);
  EXPECT_EQ(GetDirty(cb, DirtyBits::kDirtyDynamicBits), DirtyBits::kDirtyDynamicBits);

  // GetAndClearDirty() is the same as GetDirty(), except that the values are
  // also cleared.
  EXPECT_EQ(GetAndClearDirty(cb, DirtyBits::kDirtyStaticStateBit), DirtyBits::kDirtyStaticStateBit);
  EXPECT_EQ(GetAndClearDirty(cb, DirtyBits::kDirtyPipelineBit), DirtyBits::kDirtyPipelineBit);
  EXPECT_EQ(GetAndClearDirty(cb, DirtyBits::kDirtyViewportBit), DirtyBits::kDirtyViewportBit);
  EXPECT_EQ(GetAndClearDirty(cb, DirtyBits::kDirtyScissorBit), DirtyBits::kDirtyScissorBit);
  EXPECT_EQ(GetAndClearDirty(cb, DirtyBits::kDirtyDepthBiasBit), DirtyBits::kDirtyDepthBiasBit);
  EXPECT_EQ(GetAndClearDirty(cb, DirtyBits::kDirtyStencilMasksAndReferenceBit),
            DirtyBits::kDirtyStencilMasksAndReferenceBit);
  EXPECT_EQ(GetAndClearDirty(cb, DirtyBits::kDirtyStaticVertexBit),
            DirtyBits::kDirtyStaticVertexBit);
  EXPECT_EQ(GetAndClearDirty(cb, DirtyBits::kDirtyPushConstantsBit),
            DirtyBits::kDirtyPushConstantsBit);
  // All of these bits were already cleared individually above.
  EXPECT_EQ(GetAndClearDirty(cb, DirtyBits::kDirtyDynamicBits), 0u);

  // All bits were cleared above.
  EXPECT_EQ(GetDirty(cb, DirtyBits::kDirtyStaticStateBit), 0u);
  EXPECT_EQ(GetDirty(cb, DirtyBits::kDirtyPipelineBit), 0u);
  EXPECT_EQ(GetDirty(cb, DirtyBits::kDirtyViewportBit), 0u);
  EXPECT_EQ(GetDirty(cb, DirtyBits::kDirtyScissorBit), 0u);
  EXPECT_EQ(GetDirty(cb, DirtyBits::kDirtyDepthBiasBit), 0u);
  EXPECT_EQ(GetDirty(cb, DirtyBits::kDirtyStencilMasksAndReferenceBit), 0u);
  EXPECT_EQ(GetDirty(cb, DirtyBits::kDirtyStaticVertexBit), 0u);
  EXPECT_EQ(GetDirty(cb, DirtyBits::kDirtyPushConstantsBit), 0u);
  EXPECT_EQ(GetDirty(cb, DirtyBits::kDirtyDynamicBits), 0u);

  // TODO(https://fxbug.dev/42151125): ideally only submitted CommandBuffers would need to be
  // cleaned up: if a never-submitted CB is destroyed, then it shouldn't keep anything alive, and it
  // shouldn't cause problems in e.g. CommandBufferPool due to a forever-straggling buffer.
  EXPECT_TRUE(cb->Submit(nullptr));
}

// Smoke-test for CommandBufferPipelineState's bit-packing setters/getters.
VK_TEST_F(CommandBufferTest, StaticStateSetting) {
  auto escher = test::GetEscher();
  auto cb = CommandBuffer::NewForGraphics(escher, false);
  auto static_state = VulkanTester::GetStaticState(cb);

  {
    using vk::CompareOp;
    for (auto& op :
         std::vector<CompareOp>{CompareOp::eNever, CompareOp::eLess, CompareOp::eEqual,
                                CompareOp::eLessOrEqual, CompareOp::eGreater, CompareOp::eNotEqual,
                                CompareOp::eGreaterOrEqual, CompareOp::eAlways}) {
      cb->SetDepthCompareOp(op);
      EXPECT_EQ(static_state->get_depth_compare(), op);
      EXPECT_EQ(vk::CompareOp(static_state->depth_compare), op);
      EXPECT_EQ(GetAndClearDirty(cb, DirtyBits::kDirtyStaticStateBit),
                DirtyBits::kDirtyStaticStateBit);
      EXPECT_EQ(GetDirty(cb, DirtyBits::kDirtyStaticStateBit), 0u);
    }
  }

  // TODO(https://fxbug.dev/42151125): ideally only submitted CommandBuffers would need to be
  // cleaned up: if a never-submitted CB is destroyed, then it shouldn't keep anything alive, and it
  // shouldn't cause problems in e.g. CommandBufferPool due to a forever-straggling buffer.
  EXPECT_TRUE(cb->Submit(nullptr));
}

// CommandBuffer and CommandBufferPipelineState have matching setters for static state;
// the only difference is that the CommandBuffer variants set dirty bits if any changes are
// made.  This verifies that calling either variant produces the same change in the
// CommandBufferPipelineState::StaticState.
VK_TEST_F(CommandBufferTest, StaticStateSettingMatches) {
  auto escher = test::GetEscher();
  auto cb = CommandBuffer::NewForGraphics(escher, false);
  CommandBufferPipelineState cbps(nullptr);

  auto cb_static_state = VulkanTester::GetStaticState(cb);
  auto cbps_static_state = cbps.static_state();

  const std::vector<bool> kAllBools{true, false};
  const std::vector<vk::CompareOp> kAllVkCompareOps{
      vk::CompareOp::eNever,          vk::CompareOp::eLess,    vk::CompareOp::eEqual,
      vk::CompareOp::eLessOrEqual,    vk::CompareOp::eGreater, vk::CompareOp::eNotEqual,
      vk::CompareOp::eGreaterOrEqual, vk::CompareOp::eAlways};

  const std::vector<vk::BlendFactor> kAllVkBlendFactors{vk::BlendFactor::eZero,
                                                        vk::BlendFactor::eOne,
                                                        vk::BlendFactor::eSrcColor,
                                                        vk::BlendFactor::eOneMinusSrcColor,
                                                        vk::BlendFactor::eDstColor,
                                                        vk::BlendFactor::eOneMinusDstColor,
                                                        vk::BlendFactor::eSrcAlpha,
                                                        vk::BlendFactor::eOneMinusSrcAlpha,
                                                        vk::BlendFactor::eDstAlpha,
                                                        vk::BlendFactor::eOneMinusDstAlpha,
                                                        vk::BlendFactor::eConstantColor,
                                                        vk::BlendFactor::eOneMinusConstantColor,
                                                        vk::BlendFactor::eConstantAlpha,
                                                        vk::BlendFactor::eOneMinusConstantAlpha,
                                                        vk::BlendFactor::eSrcAlphaSaturate,
                                                        vk::BlendFactor::eSrc1Color,
                                                        vk::BlendFactor::eOneMinusSrc1Color,
                                                        vk::BlendFactor::eSrc1Alpha,
                                                        vk::BlendFactor::eOneMinusSrc1Alpha};
  const std::vector<vk::BlendOp> kAllVkBlendOps{vk::BlendOp::eAdd, vk::BlendOp::eSubtract,
                                                vk::BlendOp::eReverseSubtract, vk::BlendOp::eMin,
                                                vk::BlendOp::eMax};

  const std::vector<vk::StencilOp> kAllVkStencilOps{vk::StencilOp::eKeep,
                                                    vk::StencilOp::eZero,
                                                    vk::StencilOp::eReplace,
                                                    vk::StencilOp::eIncrementAndClamp,
                                                    vk::StencilOp::eDecrementAndClamp,
                                                    vk::StencilOp::eInvert,
                                                    vk::StencilOp::eIncrementAndWrap,
                                                    vk::StencilOp::eDecrementAndWrap};

  const std::vector<vk::PrimitiveTopology> kAllVkPrimitiveTopologies{
      vk::PrimitiveTopology::ePointList,
      vk::PrimitiveTopology::eLineList,
      vk::PrimitiveTopology::eLineStrip,
      vk::PrimitiveTopology::eTriangleList,
      vk::PrimitiveTopology::eTriangleStrip,
      vk::PrimitiveTopology::eTriangleFan,
      vk::PrimitiveTopology::eLineListWithAdjacency,
      vk::PrimitiveTopology::eLineStripWithAdjacency,
      vk::PrimitiveTopology::eTriangleListWithAdjacency,
      vk::PrimitiveTopology::eTriangleStripWithAdjacency,
      vk::PrimitiveTopology::ePatchList};

  const std::vector<vk::CullModeFlags> kAllVkCullModeFlags{
      vk::CullModeFlagBits::eNone, vk::CullModeFlagBits::eFront, vk::CullModeFlagBits::eBack,
      vk::CullModeFlagBits::eFrontAndBack};

  const std::vector<vk::FrontFace> kAllVkFrontFaces{vk::FrontFace::eCounterClockwise,
                                                    vk::FrontFace::eClockwise};

// Helper for StaticStateSetting test, below.  Compares setting state via 1-arg functions on both
// CommandBuffer and CommandBufferPipelineState, and verifies that both have the same effect. Also
// verifies that CommandBuffer dirty bits are set properly.
#define TEST_SETTER(SETTER_NAME, GETTER_NAME, VALUE_LIST)                \
  do {                                                                   \
    bool first = true;                                                   \
    for (const auto& val : VALUE_LIST) {                                 \
      cb->SETTER_NAME(val);                                              \
      cbps.SETTER_NAME(val);                                             \
      EXPECT_EQ(cb_static_state->GETTER_NAME(), val);                    \
      EXPECT_EQ(cbps_static_state->GETTER_NAME(), val);                  \
      EXPECT_TRUE(*cb_static_state == *cbps_static_state);               \
      if (!first) {                                                      \
        EXPECT_EQ(GetAndClearDirty(cb, DirtyBits::kDirtyStaticStateBit), \
                  DirtyBits::kDirtyStaticStateBit);                      \
        EXPECT_EQ(GetDirty(cb, DirtyBits::kDirtyStaticStateBit), 0u);    \
      }                                                                  \
      first = false;                                                     \
    }                                                                    \
  } while (0)

// Helper for StaticStateSetting test, below.  Compares setting state via 2-arg functions on both
// CommandBuffer and CommandBufferPipelineState, and verifies that both have the same effect.  Also
// verifies that CommandBuffer dirty bits are set properly.
#define TEST_SETTER2(SETTER_NAME, GETTER_NAME1, GETTER_NAME2, VALUE_LIST1, VALUE_LIST2) \
  do {                                                                                  \
    bool first = true;                                                                  \
    for (const auto& val1 : VALUE_LIST1) {                                              \
      for (const auto& val2 : VALUE_LIST2) {                                            \
        cb->SETTER_NAME(val1, val2);                                                    \
        cbps.SETTER_NAME(val1, val2);                                                   \
        EXPECT_EQ(cb_static_state->GETTER_NAME1(), val1);                               \
        EXPECT_EQ(cbps_static_state->GETTER_NAME1(), val1);                             \
        EXPECT_EQ(cb_static_state->GETTER_NAME2(), val2);                               \
        EXPECT_EQ(cbps_static_state->GETTER_NAME2(), val2);                             \
        if (!first) {                                                                   \
          EXPECT_EQ(GetAndClearDirty(cb, DirtyBits::kDirtyStaticStateBit),              \
                    DirtyBits::kDirtyStaticStateBit);                                   \
          EXPECT_EQ(GetDirty(cb, DirtyBits::kDirtyStaticStateBit), 0u);                 \
        }                                                                               \
        first = false;                                                                  \
      }                                                                                 \
    }                                                                                   \
  } while (0)

// Helper for StaticStateSetting test, below.  Compares setting state via 3-arg functions on both
// CommandBuffer and CommandBufferPipelineState, and verifies that both have the same effect.  Also
// verifies that CommandBuffer dirty bits are set properly.
#define TEST_SETTER3(SETTER_NAME, GETTER_NAME1, GETTER_NAME2, GETTER_NAME3, VALUE_LIST1, \
                     VALUE_LIST2, VALUE_LIST3)                                           \
  do {                                                                                   \
    bool first = true;                                                                   \
    for (const auto& val1 : VALUE_LIST1) {                                               \
      for (const auto& val2 : VALUE_LIST2) {                                             \
        for (const auto& val3 : VALUE_LIST3) {                                           \
          cb->SETTER_NAME(val1, val2, val3);                                             \
          cbps.SETTER_NAME(val1, val2, val3);                                            \
          EXPECT_EQ(cb_static_state->GETTER_NAME1(), val1);                              \
          EXPECT_EQ(cbps_static_state->GETTER_NAME1(), val1);                            \
          EXPECT_EQ(cb_static_state->GETTER_NAME2(), val2);                              \
          EXPECT_EQ(cbps_static_state->GETTER_NAME2(), val2);                            \
          EXPECT_EQ(cb_static_state->GETTER_NAME3(), val3);                              \
          EXPECT_EQ(cbps_static_state->GETTER_NAME3(), val3);                            \
          EXPECT_EQ(*cb_static_state, *cbps_static_state);                               \
          if (!first) {                                                                  \
            EXPECT_EQ(GetAndClearDirty(cb, DirtyBits::kDirtyStaticStateBit),             \
                      DirtyBits::kDirtyStaticStateBit);                                  \
            EXPECT_EQ(GetDirty(cb, DirtyBits::kDirtyStaticStateBit), 0u);                \
          }                                                                              \
          first = false;                                                                 \
        }                                                                                \
      }                                                                                  \
    }                                                                                    \
  } while (0)

// Helper for StaticStateSetting test, below.  Compares setting state via 4-arg functions on both
// CommandBuffer and CommandBufferPipelineState, and verifies that both have the same effect.  Also
// verifies that CommandBuffer dirty bits are set properly.
#define TEST_SETTER4(SETTER_NAME, GETTER_NAME1, GETTER_NAME2, GETTER_NAME3, GETTER_NAME4, \
                     VALUE_LIST1, VALUE_LIST2, VALUE_LIST3, VALUE_LIST4)                  \
  do {                                                                                    \
    bool first = true;                                                                    \
    for (const auto& val1 : VALUE_LIST1) {                                                \
      for (const auto& val2 : VALUE_LIST2) {                                              \
        for (const auto& val3 : VALUE_LIST3) {                                            \
          for (const auto& val4 : VALUE_LIST4) {                                          \
            cb->SETTER_NAME(val1, val2, val3, val4);                                      \
            cbps.SETTER_NAME(val1, val2, val3, val4);                                     \
            EXPECT_EQ(cb_static_state->GETTER_NAME1(), val1);                             \
            EXPECT_EQ(cbps_static_state->GETTER_NAME1(), val1);                           \
            EXPECT_EQ(cb_static_state->GETTER_NAME2(), val2);                             \
            EXPECT_EQ(cbps_static_state->GETTER_NAME2(), val2);                           \
            EXPECT_EQ(cb_static_state->GETTER_NAME3(), val3);                             \
            EXPECT_EQ(cbps_static_state->GETTER_NAME3(), val3);                           \
            EXPECT_EQ(cb_static_state->GETTER_NAME4(), val4);                             \
            EXPECT_EQ(cbps_static_state->GETTER_NAME4(), val4);                           \
            EXPECT_EQ(*cb_static_state, *cbps_static_state);                              \
            if (!first) {                                                                 \
              EXPECT_EQ(GetAndClearDirty(cb, DirtyBits::kDirtyStaticStateBit),            \
                        DirtyBits::kDirtyStaticStateBit);                                 \
              EXPECT_EQ(GetDirty(cb, DirtyBits::kDirtyStaticStateBit), 0u);               \
            }                                                                             \
            first = false;                                                                \
          }                                                                               \
        }                                                                                 \
      }                                                                                   \
    }                                                                                     \
  } while (0)

  TEST_SETTER2(SetDepthTestAndWrite, get_depth_test, get_depth_write, kAllBools, kAllBools);

  TEST_SETTER(SetWireframe, get_wireframe, kAllBools);

  TEST_SETTER(SetDepthCompareOp, get_depth_compare, kAllVkCompareOps);

  TEST_SETTER(SetBlendEnable, get_blend_enable, kAllBools);

  TEST_SETTER4(SetBlendFactors, get_src_color_blend, get_src_alpha_blend, get_dst_color_blend,
               get_dst_alpha_blend, kAllVkBlendFactors, kAllVkBlendFactors, kAllVkBlendFactors,
               kAllVkBlendFactors);

  TEST_SETTER2(SetBlendOp, get_color_blend_op, get_alpha_blend_op, kAllVkBlendOps, kAllVkBlendOps);

  TEST_SETTER(SetColorWriteMask, get_color_write_mask,
              std::vector<uint32_t>({0x0000000, 0x00000001}));

  TEST_SETTER(SetDepthBias, get_depth_bias_enable, kAllBools);
  TEST_SETTER(SetStencilTest, get_stencil_test, kAllBools);
  TEST_SETTER4(SetStencilFrontOps, get_stencil_front_compare_op, get_stencil_front_pass,
               get_stencil_front_fail, get_stencil_front_depth_fail, kAllVkCompareOps,
               kAllVkStencilOps, kAllVkStencilOps, kAllVkStencilOps);
  TEST_SETTER4(SetStencilBackOps, get_stencil_back_compare_op, get_stencil_back_pass,
               get_stencil_back_fail, get_stencil_back_depth_fail, kAllVkCompareOps,
               kAllVkStencilOps, kAllVkStencilOps, kAllVkStencilOps);

  TEST_SETTER(SetPrimitiveTopology, get_primitive_topology, kAllVkPrimitiveTopologies);

  TEST_SETTER(SetPrimitiveRestart, get_primitive_restart, kAllBools);

  TEST_SETTER3(SetMultisampleState, get_alpha_to_coverage, get_alpha_to_one, get_sample_shading,
               kAllBools, kAllBools, kAllBools);

  TEST_SETTER(SetFrontFace, get_front_face, kAllVkFrontFaces);

  TEST_SETTER(SetCullMode, get_cull_mode, kAllVkCullModeFlags);

#undef TEST_SETTER
#undef TEST_SETTER2
#undef TEST_SETTER3
#undef TEST_SETTER4

  // TODO(https://fxbug.dev/42151125): ideally only submitted CommandBuffers would need to be
  // cleaned up: if a never-submitted CB is destroyed, then it shouldn't keep anything alive, and it
  // shouldn't cause problems in e.g. CommandBufferPool due to a forever-straggling buffer.
  EXPECT_TRUE(cb->Submit(nullptr));
}

VK_TEST_F(CommandBufferTest, AddWaitSemaphoreIgnoresNullAndDeduplicatesSamePointer) {
  auto escher = test::GetEscher();
  auto sem1 = Semaphore::New(escher->vk_device());
  auto sem2 = Semaphore::New(escher->vk_device());
  EXPECT_EQ(sem1->koid(), Semaphore::kInvalidKoid);
  EXPECT_EQ(sem2->koid(), Semaphore::kInvalidKoid);

  // Submit a command buffer that signals sem1 and sem2 so that the subsequent command buffer can
  // wait on them cleanly.
  auto signal_cb = CommandBuffer::NewForGraphics(escher, false);
  signal_cb->AddSignalSemaphore(sem1);
  signal_cb->AddSignalSemaphore(sem2);
  EXPECT_TRUE(signal_cb->Submit(nullptr));

  auto cb = CommandBuffer::NewForGraphics(escher, false);
  cb->AddWaitSemaphore(SemaphorePtr(), vk::PipelineStageFlagBits::eBottomOfPipe);
  EXPECT_EQ(cb->NumWaitSemaphores(), 0u);
  EXPECT_TRUE(GetWaitSemaphores(cb).empty());

  cb->AddWaitSemaphore(sem1, vk::PipelineStageFlagBits::eVertexShader);
  EXPECT_EQ(cb->NumWaitSemaphores(), 1u);
  ASSERT_EQ(GetWaitSemaphores(cb).size(), 1u);
  EXPECT_EQ(GetWaitSemaphores(cb)[0], sem1);
  ASSERT_EQ(GetWaitSemaphoreStages(cb).size(), 1u);
  EXPECT_EQ(GetWaitSemaphoreStages(cb)[0], vk::PipelineStageFlagBits::eVertexShader);

  // Adding the same `SemaphorePtr` again must coalesce into the existing entry and bitwise-OR the
  // pipeline stage flags.
  cb->AddWaitSemaphore(sem1, vk::PipelineStageFlagBits::eFragmentShader);
  EXPECT_EQ(cb->NumWaitSemaphores(), 1u);
  ASSERT_EQ(GetWaitSemaphores(cb).size(), 1u);
  EXPECT_EQ(GetWaitSemaphores(cb)[0], sem1);
  ASSERT_EQ(GetWaitSemaphoreStages(cb).size(), 1u);
  EXPECT_EQ(GetWaitSemaphoreStages(cb)[0],
            vk::PipelineStageFlagBits::eVertexShader | vk::PipelineStageFlagBits::eFragmentShader);

  // Distinct unimported semaphores both have `koid() == Semaphore::kInvalidKoid` and must not be
  // coalesced.
  cb->AddWaitSemaphore(sem2, vk::PipelineStageFlagBits::eTransfer);
  EXPECT_EQ(cb->NumWaitSemaphores(), 2u);
  ASSERT_EQ(GetWaitSemaphores(cb).size(), 2u);
  EXPECT_EQ(GetWaitSemaphores(cb)[0], sem1);
  EXPECT_EQ(GetWaitSemaphores(cb)[1], sem2);
  ASSERT_EQ(GetWaitSemaphoreStages(cb).size(), 2u);
  EXPECT_EQ(GetWaitSemaphoreStages(cb)[1], vk::PipelineStageFlagBits::eTransfer);

  // Adding `sem2` a second time must merge into index 1 without modifying index 0.
  cb->AddWaitSemaphore(sem2, vk::PipelineStageFlagBits::eComputeShader);
  EXPECT_EQ(cb->NumWaitSemaphores(), 2u);
  ASSERT_EQ(GetWaitSemaphores(cb).size(), 2u);
  EXPECT_EQ(GetWaitSemaphores(cb)[0], sem1);
  EXPECT_EQ(GetWaitSemaphores(cb)[1], sem2);
  ASSERT_EQ(GetWaitSemaphoreStages(cb).size(), 2u);
  EXPECT_EQ(GetWaitSemaphoreStages(cb)[0],
            vk::PipelineStageFlagBits::eVertexShader | vk::PipelineStageFlagBits::eFragmentShader);
  EXPECT_EQ(GetWaitSemaphoreStages(cb)[1],
            vk::PipelineStageFlagBits::eTransfer | vk::PipelineStageFlagBits::eComputeShader);

  EXPECT_TRUE(cb->Submit(nullptr));
}

VK_TEST_F(CommandBufferTest, AddSignalSemaphoreIgnoresNullAndDeduplicatesSamePointer) {
  auto escher = test::GetEscher();
  auto cb = CommandBuffer::NewForGraphics(escher, false);

  auto sem1 = Semaphore::New(escher->vk_device());
  auto sem2 = Semaphore::New(escher->vk_device());
  EXPECT_EQ(sem1->koid(), Semaphore::kInvalidKoid);
  EXPECT_EQ(sem2->koid(), Semaphore::kInvalidKoid);

  cb->AddSignalSemaphore(SemaphorePtr());
  EXPECT_EQ(cb->NumSignalSemaphores(), 0u);
  EXPECT_FALSE(cb->ContainsSignalSemaphore(SemaphorePtr()));

  cb->AddSignalSemaphore(sem1);
  EXPECT_EQ(cb->NumSignalSemaphores(), 1u);
  EXPECT_FALSE(cb->ContainsSignalSemaphore(SemaphorePtr()));
  EXPECT_TRUE(cb->ContainsSignalSemaphore(sem1));
  EXPECT_FALSE(cb->ContainsSignalSemaphore(sem2));

  cb->AddSignalSemaphore(sem1);
  EXPECT_EQ(cb->NumSignalSemaphores(), 1u);

  // Distinct unimported semaphores both have `koid() == Semaphore::kInvalidKoid` and must not be
  // coalesced.
  cb->AddSignalSemaphore(sem2);
  EXPECT_EQ(cb->NumSignalSemaphores(), 2u);
  EXPECT_TRUE(cb->ContainsSignalSemaphore(sem2));

  EXPECT_TRUE(cb->Submit(nullptr));
}

#ifdef __Fuchsia__
VK_TEST_F(CommandBufferTest, AddWaitSemaphoreDeduplicatesSameKoidAndMergesStages) {
  auto escher = test::GetEscher();
  auto cb = CommandBuffer::NewForGraphics(escher, false);

  zx::event event1;
  ASSERT_EQ(zx::event::create(0u, &event1), ZX_OK);
  zx::event event1_dup1;
  zx::event event1_dup2;
  ASSERT_EQ(event1.duplicate(ZX_RIGHT_SAME_RIGHTS, &event1_dup1), ZX_OK);
  ASSERT_EQ(event1.duplicate(ZX_RIGHT_SAME_RIGHTS, &event1_dup2), ZX_OK);

  zx::event event2;
  ASSERT_EQ(zx::event::create(0u, &event2), ZX_OK);
  zx::event event2_dup;
  ASSERT_EQ(event2.duplicate(ZX_RIGHT_SAME_RIGHTS, &event2_dup), ZX_OK);

  // Import two duplicate handles to `event1` into two distinct `Semaphore` objects.
  auto sem1_a = escher->semaphore_pool()->AllocateAndImport(std::move(event1_dup1));
  auto sem1_b = escher->semaphore_pool()->AllocateAndImport(std::move(event1_dup2));
  auto sem2 = escher->semaphore_pool()->AllocateAndImport(std::move(event2_dup));

  ASSERT_NE(sem1_a, sem1_b);
  EXPECT_NE(sem1_a->vk_semaphore(), sem1_b->vk_semaphore());
  EXPECT_NE(sem1_a->koid(), Semaphore::kInvalidKoid);
  EXPECT_EQ(sem1_a->koid(), sem1_b->koid());
  EXPECT_NE(sem1_a->koid(), sem2->koid());

  cb->AddWaitSemaphore(sem1_a, vk::PipelineStageFlagBits::eColorAttachmentOutput);
  EXPECT_EQ(cb->NumWaitSemaphores(), 1u);
  ASSERT_EQ(GetWaitSemaphores(cb).size(), 1u);
  EXPECT_EQ(GetWaitSemaphores(cb)[0], sem1_a);

  // Adding a distinct `Semaphore` wrapping the same underlying Zircon event must coalesce into the
  // existing wait entry and merge pipeline stages, preventing a double-wait deadlock on submit.
  cb->AddWaitSemaphore(sem1_b, vk::PipelineStageFlagBits::eTransfer);
  EXPECT_EQ(cb->NumWaitSemaphores(), 1u);
  ASSERT_EQ(GetWaitSemaphores(cb).size(), 1u);
  EXPECT_EQ(GetWaitSemaphores(cb)[0], sem1_a);
  ASSERT_EQ(GetWaitSemaphoreStages(cb).size(), 1u);
  EXPECT_EQ(GetWaitSemaphoreStages(cb)[0], vk::PipelineStageFlagBits::eColorAttachmentOutput |
                                               vk::PipelineStageFlagBits::eTransfer);

  cb->AddWaitSemaphore(sem2, vk::PipelineStageFlagBits::eFragmentShader);
  EXPECT_EQ(cb->NumWaitSemaphores(), 2u);
  ASSERT_EQ(GetWaitSemaphores(cb).size(), 2u);
  EXPECT_EQ(GetWaitSemaphores(cb)[0], sem1_a);
  EXPECT_EQ(GetWaitSemaphores(cb)[1], sem2);

  // The wait count and merged stage assertions above are what this test verifies; signal both
  // events so `Submit()` and `TearDown()` complete cleanly.
  ASSERT_EQ(event1.signal(0u, ZX_EVENT_SIGNALED), ZX_OK);
  ASSERT_EQ(event2.signal(0u, ZX_EVENT_SIGNALED), ZX_OK);
  EXPECT_TRUE(cb->Submit(nullptr));
}

VK_TEST_F(CommandBufferTest, AddSignalSemaphoreDeduplicatesSameKoid) {
  auto escher = test::GetEscher();
  auto cb = CommandBuffer::NewForGraphics(escher, false);

  zx::event event1;
  ASSERT_EQ(zx::event::create(0u, &event1), ZX_OK);
  zx::event event1_dup1;
  zx::event event1_dup2;
  ASSERT_EQ(event1.duplicate(ZX_RIGHT_SAME_RIGHTS, &event1_dup1), ZX_OK);
  ASSERT_EQ(event1.duplicate(ZX_RIGHT_SAME_RIGHTS, &event1_dup2), ZX_OK);

  zx::event event2;
  ASSERT_EQ(zx::event::create(0u, &event2), ZX_OK);
  zx::event event2_dup;
  ASSERT_EQ(event2.duplicate(ZX_RIGHT_SAME_RIGHTS, &event2_dup), ZX_OK);

  // Import one handle via `SemaphorePool::AllocateAndImport` and one via `GetSemaphoreForEvent` to
  // verify that both import paths record the event KOID.
  auto sem1_a = escher->semaphore_pool()->AllocateAndImport(std::move(event1_dup1));
  auto sem1_b = GetSemaphoreForEvent(escher->device(), std::move(event1_dup2));
  auto sem2 = escher->semaphore_pool()->AllocateAndImport(std::move(event2_dup));

  ASSERT_NE(sem1_a, sem1_b);
  EXPECT_TRUE(sem1_b->is_imported());
  EXPECT_NE(sem1_a->koid(), Semaphore::kInvalidKoid);
  EXPECT_EQ(sem1_a->koid(), sem1_b->koid());
  EXPECT_NE(sem1_a->koid(), sem2->koid());

  cb->AddSignalSemaphore(sem1_a);
  EXPECT_EQ(cb->NumSignalSemaphores(), 1u);
  EXPECT_TRUE(cb->ContainsSignalSemaphore(sem1_a));
  EXPECT_TRUE(cb->ContainsSignalSemaphore(sem1_b));
  EXPECT_FALSE(cb->ContainsSignalSemaphore(sem2));

  cb->AddSignalSemaphore(sem1_b);
  EXPECT_EQ(cb->NumSignalSemaphores(), 1u);

  cb->AddSignalSemaphore(sem2);
  EXPECT_EQ(cb->NumSignalSemaphores(), 2u);
  EXPECT_TRUE(cb->ContainsSignalSemaphore(sem2));

  EXPECT_TRUE(cb->Submit(nullptr));
  EXPECT_EQ(event1.wait_one(ZX_EVENT_SIGNALED, zx::deadline_after(zx::sec(30)), nullptr), ZX_OK);
  EXPECT_EQ(event2.wait_one(ZX_EVENT_SIGNALED, zx::deadline_after(zx::sec(30)), nullptr), ZX_OK);
}
#endif

// Verifies that calling `Cleanup()` from within a `CommandBufferFinishedCallback` runs `cb1`'s
// callback once, keeps an unsubmitted `cb2` pending in `pending_buffers_`, and lets a later
// `Cleanup()` drain `cb2` after it is submitted (https://fxbug.dev/519646989).
VK_TEST_F(CommandBufferTest, ReentrantCleanupDoesNotCorruptPendingQueue) {
  auto escher = test::GetEscher();
  auto cb1 = CommandBuffer::NewForGraphics(escher, false);
  // Allocate `cb2` before submitting `cb1` so `cb2` sits right behind `cb1` in `pending_buffers_`
  // in an unsubmitted (not-ready-to-retire) state.
  auto cb2 = CommandBuffer::NewForGraphics(escher, false);

  int cb1_callback_count = 0;
  int cb2_callback_count = 0;

  EXPECT_TRUE(cb1->Submit([&]() {
    ++cb1_callback_count;
    // Nested `Cleanup()` returns false immediately; the second call checks that the re-entrancy
    // guard remains set after the first nested call returns.
    EXPECT_FALSE(escher->Cleanup());
    EXPECT_FALSE(escher->Cleanup());
  }));

  EXPECT_VK_SUCCESS(escher->vk_device().waitIdle());
  // `cb1` should retire and run its callback once, while `cb2` remains pending because it has not
  // been submitted yet.
  EXPECT_FALSE(escher->Cleanup());
  EXPECT_EQ(cb1_callback_count, 1);
  EXPECT_EQ(cb2_callback_count, 0);

  // Now submit `cb2` and verify a subsequent `Cleanup()` drains it cleanly.
  EXPECT_TRUE(cb2->Submit([&]() { ++cb2_callback_count; }));
  EXPECT_VK_SUCCESS(escher->vk_device().waitIdle());
  EXPECT_TRUE(escher->Cleanup());
  EXPECT_EQ(cb1_callback_count, 1);
  EXPECT_EQ(cb2_callback_count, 1);
}

// Verifies that `CommandBufferPool::Cleanup()` returns a retired buffer to `free_buffers_` and
// notifies `CommandBufferSequencer` before running the buffer's finished callback.
VK_TEST_F(CommandBufferTest, CleanupCompletesRetirementBeforeRunningCallback) {
  auto escher = test::GetEscher();
  BufferCache buffer_cache(escher->GetWeakPtr());
  impl::CommandBufferPool pool(
      escher->vk_device(), escher->device()->vk_main_queue(),
      escher->device()->vk_main_queue_family(), escher->command_buffer_sequencer(),
      /*supports_graphics_and_compute=*/true, /*use_protected_memory=*/false);

  BufferPtr host_buffer = buffer_cache.NewHostBuffer(256);
  ASSERT_TRUE(host_buffer);
  EXPECT_EQ(buffer_cache.free_buffer_count(), 0u);

  impl::CommandBuffer* first_cb = pool.GetCommandBuffer();
  first_cb->KeepAlive(host_buffer);

  impl::CommandBuffer* reused_cb = nullptr;
  bool second_callback_ran = false;

  EXPECT_TRUE(
      first_cb->Submit(pool.queue(), [&, captured_buffer = std::move(host_buffer)]() mutable {
        // Even though `first_cb` was the only pending buffer and has already been popped from
        // `pending_buffers_`, the initial `pool.Cleanup()` call is still running this callback and
        // has not finished yet, so a nested `pool.Cleanup()` call must return false.
        EXPECT_FALSE(pool.Cleanup());

        // Because `CommandBufferFinished()` ran before this callback, dropping the last reference
        // to `captured_buffer` recycles it immediately into `buffer_cache` without deferring.
        EXPECT_EQ(buffer_cache.free_buffer_count(), 0u);
        captured_buffer.reset();
        EXPECT_EQ(buffer_cache.free_buffer_count(), 1u);

        // Because `first_cb` was pushed to `free_buffers_` before this callback ran, requesting a
        // new `CommandBuffer` reuses `first_cb` instead of allocating a second Vulkan command
        // buffer.
        reused_cb = pool.GetCommandBuffer();
        EXPECT_EQ(reused_cb, first_cb);
        EXPECT_TRUE(reused_cb->Submit(pool.queue(), [&]() { second_callback_ran = true; }));
        EXPECT_VK_SUCCESS(escher->vk_device().waitIdle());
      }));

  EXPECT_VK_SUCCESS(escher->vk_device().waitIdle());
  EXPECT_TRUE(pool.Cleanup());
  EXPECT_EQ(reused_cb, first_cb);
  EXPECT_TRUE(second_callback_ran);
  EXPECT_EQ(buffer_cache.free_buffer_count(), 1u);
}

// Verifies that when a `CommandBufferFinishedCallback` submits a new command buffer (`cb3`) and
// calls `Cleanup()`, already-pending buffers (`cb2`) and `cb3` are deferred to the active
// `Cleanup()` call on the stack and run their callbacks in FIFO order after `cb1`'s callback
// returns.
VK_TEST_F(CommandBufferTest, ReentrantCleanupPreservesFifoOrder) {
  auto escher = test::GetEscher();
  auto cb1 = CommandBuffer::NewForGraphics(escher, false);
  auto cb2 = CommandBuffer::NewForGraphics(escher, false);

  std::vector<int> execution_order;
  CommandBufferPtr cb3;

  EXPECT_TRUE(cb1->Submit([&]() {
    execution_order.push_back(1);
    cb3 = CommandBuffer::NewForGraphics(escher, false);
    EXPECT_TRUE(cb3->Submit([&]() { execution_order.push_back(3); }));
    EXPECT_VK_SUCCESS(escher->vk_device().waitIdle());
    // Nested `Cleanup()` returns false without retiring `cb2` or `cb3`; the ongoing `Cleanup()`
    // call will continue draining `pending_buffers_` in FIFO order (`cb2`, then `cb3`) after this
    // callback returns.
    EXPECT_FALSE(escher->Cleanup());
    EXPECT_EQ(execution_order, std::vector<int>{1});
  }));
  EXPECT_TRUE(cb2->Submit([&]() { execution_order.push_back(2); }));

  EXPECT_VK_SUCCESS(escher->vk_device().waitIdle());
  EXPECT_TRUE(escher->Cleanup());

  const std::vector<int> expected_order = {1, 2, 3};
  EXPECT_EQ(execution_order, expected_order);
}

// Verifies that when CommandBuffer::Submit() fails, Retire() cleans up the buffer and releases
// captured resources without invoking the finished callback (https://fxbug.dev/519645546).
VK_TEST_F(CommandBufferTest, FailedSubmitSkipsCallbackAndRecyclesResources) {
  auto escher = test::GetEscher();
  BufferCache buffer_cache(escher->GetWeakPtr());
  impl::CommandBufferPool pool(
      escher->vk_device(), escher->device()->vk_main_queue(),
      escher->device()->vk_main_queue_family(), escher->command_buffer_sequencer(),
      /*supports_graphics_and_compute=*/true, /*use_protected_memory=*/false);

  BufferPtr host_buffer = buffer_cache.NewHostBuffer(256);
  ASSERT_TRUE(host_buffer);
  EXPECT_EQ(buffer_cache.free_buffer_count(), 0u);

  impl::CommandBuffer* first_cb = pool.GetCommandBuffer();
  first_cb->KeepAlive(host_buffer);

  bool failed_callback_ran = false;
  bool captured_closure_destroyed = false;
  EXPECT_FALSE(first_cb->Submit(vk::Queue(), [&, captured_buffer = std::move(host_buffer),
                                              on_destroy = fit::defer([&]() {
                                                captured_closure_destroyed = true;
                                              })]() { failed_callback_ran = true; }));

  // Submit() must retain `callback_` until Retire() rather than destroying it immediately.
  EXPECT_FALSE(captured_closure_destroyed);
  EXPECT_EQ(buffer_cache.free_buffer_count(), 0u);

  // Cleanup() retires `first_cb`, drops its callback without running it, and recycles
  // `captured_buffer` into `buffer_cache`.
  EXPECT_TRUE(pool.Cleanup());
  EXPECT_FALSE(failed_callback_ran);
  EXPECT_TRUE(captured_closure_destroyed);
  EXPECT_EQ(buffer_cache.free_buffer_count(), 1u);

  // Verify `first_cb` was reset and returned to `free_buffers_` with no stale callback retained.
  impl::CommandBuffer* reused_cb = pool.GetCommandBuffer();
  EXPECT_EQ(reused_cb, first_cb);
  bool reused_callback_ran = false;
  EXPECT_TRUE(reused_cb->Submit(pool.queue(), [&]() { reused_callback_ran = true; }));
  EXPECT_VK_SUCCESS(escher->vk_device().waitIdle());
  EXPECT_TRUE(pool.Cleanup());
  EXPECT_FALSE(failed_callback_ran);
  EXPECT_TRUE(reused_callback_ran);
}

// Verifies that when a command buffer fails Submit() behind an earlier pending buffer in the same
// pool, its captured resources remain alive until the earlier buffer has retired.
VK_TEST_F(CommandBufferTest, FailedSubmitRetainsCapturesUntilPriorPendingBuffersRetire) {
  auto escher = test::GetEscher();
  auto cb1 = CommandBuffer::NewForGraphics(escher, false);
  auto cb2 = CommandBuffer::NewForGraphics(escher, false);

  bool cb1_callback_ran = false;
  bool cb2_callback_ran = false;
  bool cb2_captures_destroyed = false;

  // Fail submission of `cb2` while `cb1` is still unsubmitted at the front of `pending_buffers_`.
  EXPECT_FALSE(cb2->Submit(vk::Queue(), [&, on_destroy = fit::defer([&]() {
                                              cb2_captures_destroyed = true;
                                            })]() { cb2_callback_ran = true; }));
  EXPECT_FALSE(cb2_captures_destroyed);

  // Because `cb1` has not retired yet, Cleanup() must not retire `cb2` or destroy its captures.
  EXPECT_FALSE(escher->Cleanup());
  EXPECT_FALSE(cb2_callback_ran);
  EXPECT_FALSE(cb2_captures_destroyed);

  // Once `cb1` is submitted and finishes, Cleanup() retires both `cb1` and `cb2` in FIFO order,
  // running `cb1`'s callback and destroying `cb2`'s captures without invoking `cb2`'s callback.
  EXPECT_TRUE(cb1->Submit([&]() {
    cb1_callback_ran = true;
    // `cb2` sits behind `cb1`, so `cb2`'s captures must still be alive while `cb1`'s callback runs.
    EXPECT_FALSE(cb2_captures_destroyed);
  }));
  EXPECT_VK_SUCCESS(escher->vk_device().waitIdle());
  EXPECT_TRUE(escher->Cleanup());
  EXPECT_TRUE(cb1_callback_ran);
  EXPECT_FALSE(cb2_callback_ran);
  EXPECT_TRUE(cb2_captures_destroyed);
}

// Verifies that a failed submission on the transfer pool waiting on a semaphore from the graphics
// pool does not run its completion callback when cleaned up.
VK_TEST_F(CommandBufferTest, FailedSubmitWithWaitSemaphoreDoesNotRunCallback) {
  auto escher = test::GetEscher();
  auto sem = Semaphore::New(escher->vk_device());

  auto graphics_cb = CommandBuffer::NewForGraphics(escher, false);
  graphics_cb->AddSignalSemaphore(sem);

  auto transfer_cb = CommandBuffer::NewForTransfer(escher);
  transfer_cb->AddWaitSemaphore(sem, vk::PipelineStageFlagBits::eTransfer);

  bool transfer_callback_ran = false;
  EXPECT_FALSE(transfer_cb->Submit(vk::Queue(), [&]() { transfer_callback_ran = true; }));

  // Even if Cleanup() runs before `graphics_cb` is submitted or completed, `transfer_cb`'s
  // callback must not be invoked.
  EXPECT_FALSE(escher->Cleanup());
  EXPECT_FALSE(transfer_callback_ran);

  // Submit and retire `graphics_cb` so all pending buffers are cleaned up, and verify that
  // `transfer_cb`'s callback still never ran.
  bool graphics_callback_ran = false;
  EXPECT_TRUE(graphics_cb->Submit([&]() { graphics_callback_ran = true; }));
  EXPECT_VK_SUCCESS(escher->vk_device().waitIdle());
  EXPECT_TRUE(escher->Cleanup());
  EXPECT_TRUE(graphics_callback_ran);
  EXPECT_FALSE(transfer_callback_ran);
}

// Verifies that Frame::EndFrame() skips `frame_retired_callback` on a failed submission while still
// resetting Frame's internal state and releasing `keep_alive_` resources upon retirement.
VK_TEST_F(CommandBufferTest, FrameEndFrameFailedSubmitSkipsCallbackAndCleansUpFrame) {
  auto escher = test::GetEscher();
  BufferCache buffer_cache(escher->GetWeakPtr());
  BufferPtr host_buffer = buffer_cache.NewHostBuffer(256);
  ASSERT_TRUE(host_buffer);

  bool frame_retired_callback_ran = false;
  {
    auto frame = escher->NewFrame("test_frame", 0, /*enable_gpu_logging=*/false);
    // Submit a valid partial frame first and allocate a uniform buffer so `frame` has in-flight
    // resources in `keep_alive_` when EndFrame() is called.
    frame->AllocateUniform(64, 16);
    frame->SubmitPartialFrame(SemaphorePtr());

    frame->cmds()->KeepAlive(host_buffer);
    host_buffer = nullptr;
    EXPECT_EQ(buffer_cache.free_buffer_count(), 0u);

    // Force the final submission in EndFrame() to fail, and skip immediate Cleanup() so `frame`
    // leaves scope while the command buffers are still unretired.
    SetQueueForTest(frame, vk::Queue());
    frame->EndFrame(
        SemaphorePtr(), [&]() { frame_retired_callback_ran = true; },
        /*skip_escher_cleanup=*/true);
  }

  // Until Cleanup() retires the command buffers, `this_frame` inside the failed command buffer's
  // deferred cleanup action keeps `Frame` and its `keep_alive_` resources alive, and `host_buffer`
  // is not recycled into `buffer_cache`.
  EXPECT_FALSE(frame_retired_callback_ran);
  EXPECT_EQ(buffer_cache.free_buffer_count(), 0u);

  EXPECT_VK_SUCCESS(escher->vk_device().waitIdle());
  EXPECT_TRUE(escher->Cleanup());
  EXPECT_FALSE(frame_retired_callback_ran);
  EXPECT_EQ(buffer_cache.free_buffer_count(), 1u);
}

VK_TEST_F(CommandBufferTest, WaitOnOldestPendingCommandBufferTracksFrontOfSinglePool) {
  constexpr uint64_t kTimeoutNs = 1'000'000'000ULL;
  auto escher = test::GetEscher();
  impl::CommandBufferPool* pool = escher->command_buffer_pool();

  EXPECT_EQ(0U, pool->OldestPendingSequenceNumber());
  EXPECT_FALSE(pool->WaitOnOldestPendingCommandBuffer(kTimeoutNs));
  EXPECT_FALSE(WaitOnOldestPendingCommandBuffer(escher, kTimeoutNs));

  impl::CommandBuffer* cb1 = pool->GetCommandBuffer();
  impl::CommandBuffer* cb2 = pool->GetCommandBuffer();
  const uint64_t seq1 = cb1->sequence_number();
  const uint64_t seq2 = cb2->sequence_number();
  ASSERT_LT(seq1, seq2);

  bool cb1_submitted = false;
  bool cb2_submitted = false;
  auto submit_unsubmitted = fit::defer([&] {
    if (!cb1_submitted) {
      EXPECT_TRUE(cb1->Submit(pool->queue(), nullptr));
    }
    if (!cb2_submitted) {
      EXPECT_TRUE(cb2->Submit(pool->queue(), nullptr));
    }
  });

  EXPECT_EQ(seq1, pool->OldestPendingSequenceNumber());

  // Submitting `cb2` while `cb1` at the front of `pending_buffers_` is still
  // unsubmitted must still report `seq1` and return false without waiting.
  cb2_submitted = true;
  ASSERT_TRUE(cb2->Submit(pool->queue(), nullptr));
  ASSERT_EQ(vk::Result::eSuccess, escher->vk_device().waitIdle());
  EXPECT_EQ(seq1, pool->OldestPendingSequenceNumber());
  EXPECT_FALSE(pool->WaitOnOldestPendingCommandBuffer(kTimeoutNs));
  EXPECT_FALSE(WaitOnOldestPendingCommandBuffer(escher, kTimeoutNs));

  // Once `cb1` is submitted and finishes, waiting returns true without retiring
  // `cb1` until `Cleanup()` runs.
  cb1_submitted = true;
  ASSERT_TRUE(cb1->Submit(pool->queue(), nullptr));
  ASSERT_EQ(vk::Result::eSuccess, escher->vk_device().waitIdle());
  EXPECT_TRUE(pool->WaitOnOldestPendingCommandBuffer(kTimeoutNs));
  EXPECT_TRUE(WaitOnOldestPendingCommandBuffer(escher, kTimeoutNs));
  EXPECT_EQ(seq1, pool->OldestPendingSequenceNumber());

  EXPECT_TRUE(escher->Cleanup());
  EXPECT_EQ(0U, pool->OldestPendingSequenceNumber());
}

VK_TEST_F(CommandBufferTest, WaitOnOldestPendingCommandBufferSelectsLowestSequenceAcrossPools) {
  constexpr uint64_t kTimeoutNs = 1'000'000'000ULL;
  auto escher = test::GetEscher();
  impl::CommandBufferPool* main_pool = escher->command_buffer_pool();
  impl::CommandBufferPool* transfer_pool = escher->transfer_command_buffer_pool();
  if (!transfer_pool) {
    GTEST_SKIP() << "Device has no dedicated transfer command buffer pool.";
  }

  // Case 0: a submitted buffer only in `transfer_pool` returns true and stays
  // pending until `Cleanup()` retires it.
  {
    impl::CommandBuffer* transfer_cb = transfer_pool->GetCommandBuffer();
    const uint64_t transfer_seq = transfer_cb->sequence_number();
    ASSERT_TRUE(transfer_cb->Submit(transfer_pool->queue(), nullptr));
    ASSERT_VK_SUCCESS(escher->vk_device().waitIdle());

    EXPECT_TRUE(WaitOnOldestPendingCommandBuffer(escher, kTimeoutNs));
    EXPECT_EQ(transfer_seq, transfer_pool->OldestPendingSequenceNumber());
    EXPECT_TRUE(escher->Cleanup());
    EXPECT_EQ(0U, transfer_pool->OldestPendingSequenceNumber());
  }

  // Case 1: older submitted buffer in `transfer_pool` (`seq1`) and newer
  // unsubmitted buffer in `main_pool` (`seq2 > seq1`).
  {
    impl::CommandBuffer* transfer_cb = transfer_pool->GetCommandBuffer();
    impl::CommandBuffer* main_cb = main_pool->GetCommandBuffer();
    ASSERT_LT(transfer_cb->sequence_number(), main_cb->sequence_number());

    bool main_submitted = false;
    auto submit_main = fit::defer([&] {
      if (!main_submitted) {
        EXPECT_TRUE(main_cb->Submit(main_pool->queue(), nullptr));
      }
      EXPECT_VK_SUCCESS(escher->vk_device().waitIdle());
      EXPECT_TRUE(escher->Cleanup());
    });

    ASSERT_TRUE(transfer_cb->Submit(transfer_pool->queue(), nullptr));
    ASSERT_EQ(vk::Result::eSuccess, escher->vk_device().waitIdle());

    EXPECT_TRUE(WaitOnOldestPendingCommandBuffer(escher, kTimeoutNs));

    main_submitted = true;
    ASSERT_TRUE(main_cb->Submit(main_pool->queue(), nullptr));
    ASSERT_EQ(vk::Result::eSuccess, escher->vk_device().waitIdle());
    EXPECT_TRUE(escher->Cleanup());
  }

  // Case 2: older unsubmitted buffer in `main_pool` (`seq1`) and newer
  // submitted buffer in `transfer_pool` (`seq2 > seq1`).
  {
    impl::CommandBuffer* main_cb = main_pool->GetCommandBuffer();
    impl::CommandBuffer* transfer_cb = transfer_pool->GetCommandBuffer();
    ASSERT_LT(main_cb->sequence_number(), transfer_cb->sequence_number());

    bool main_submitted = false;
    auto submit_main = fit::defer([&] {
      if (!main_submitted) {
        EXPECT_TRUE(main_cb->Submit(main_pool->queue(), nullptr));
      }
      EXPECT_VK_SUCCESS(escher->vk_device().waitIdle());
      EXPECT_TRUE(escher->Cleanup());
    });

    ASSERT_TRUE(transfer_cb->Submit(transfer_pool->queue(), nullptr));
    ASSERT_EQ(vk::Result::eSuccess, escher->vk_device().waitIdle());

    EXPECT_FALSE(WaitOnOldestPendingCommandBuffer(escher, kTimeoutNs));

    main_submitted = true;
    ASSERT_TRUE(main_cb->Submit(main_pool->queue(), nullptr));
    ASSERT_EQ(vk::Result::eSuccess, escher->vk_device().waitIdle());
    EXPECT_TRUE(escher->Cleanup());
  }
}

// Verifies that waiting from inside a `CommandBufferFinishedCallback` returns false without
// waiting, because the active `Cleanup()` on that pool would skip a nested `Cleanup()` and leave
// the waited-on buffer unretired.
VK_TEST_F(CommandBufferTest, WaitOnOldestPendingCommandBufferSkipsWaitDuringReentrantCleanup) {
  constexpr uint64_t kTimeoutNs = 1'000'000'000ULL;
  auto escher = test::GetEscher();
  impl::CommandBufferPool* pool = escher->command_buffer_pool();

  impl::CommandBuffer* cb1 = pool->GetCommandBuffer();
  impl::CommandBuffer* cb2 = pool->GetCommandBuffer();
  const uint64_t seq2 = cb2->sequence_number();

  bool callback_ran = false;
  bool cb1_submitted = false;
  bool cb2_submitted = false;
  // Retire both buffers before the stack captures of `cb1`'s callback go out of scope.
  auto submit_and_drain = fit::defer([&] {
    if (!cb1_submitted) {
      EXPECT_TRUE(cb1->Submit(pool->queue(), nullptr));
    }
    if (!cb2_submitted) {
      EXPECT_TRUE(cb2->Submit(pool->queue(), nullptr));
    }
    EXPECT_VK_SUCCESS(escher->vk_device().waitIdle());
    EXPECT_TRUE(escher->Cleanup());
  });

  cb1_submitted = true;
  ASSERT_TRUE(cb1->Submit(pool->queue(), [&] {
    callback_ran = true;
    // `cb2` is submitted and signaled at the front of `pending_buffers_`.
    EXPECT_EQ(seq2, pool->OldestPendingSequenceNumber());
    EXPECT_FALSE(pool->WaitOnOldestPendingCommandBuffer(kTimeoutNs));
    EXPECT_FALSE(WaitOnOldestPendingCommandBuffer(escher, kTimeoutNs));
  }));
  cb2_submitted = true;
  ASSERT_TRUE(cb2->Submit(pool->queue(), nullptr));
  ASSERT_VK_SUCCESS(escher->vk_device().waitIdle());

  EXPECT_TRUE(escher->Cleanup());
  EXPECT_TRUE(callback_ran);
  EXPECT_EQ(0U, pool->OldestPendingSequenceNumber());
}

VK_TEST_F(CommandBufferTest, NeedsCleanupTracksPendingCommandBuffers) {
  auto escher = test::GetEscher();
  EXPECT_FALSE(escher->NeedsCleanup());
  EXPECT_FALSE(escher->command_buffer_pool()->has_pending_command_buffers());

  auto graphics_cb = CommandBuffer::NewForGraphics(escher, /*use_protected_memory=*/false);
  EXPECT_TRUE(escher->command_buffer_pool()->has_pending_command_buffers());
  EXPECT_TRUE(escher->NeedsCleanup());

  ASSERT_TRUE(graphics_cb->Submit(nullptr));
  ASSERT_VK_SUCCESS(escher->vk_device().waitIdle());
  EXPECT_TRUE(escher->NeedsCleanup());

  EXPECT_TRUE(escher->Cleanup());
  EXPECT_FALSE(escher->command_buffer_pool()->has_pending_command_buffers());
  EXPECT_FALSE(escher->NeedsCleanup());

  if (auto* transfer_pool = escher->transfer_command_buffer_pool()) {
    auto transfer_cb = CommandBuffer::NewForTransfer(escher);
    EXPECT_TRUE(transfer_pool->has_pending_command_buffers());
    EXPECT_TRUE(escher->NeedsCleanup());
    ASSERT_TRUE(transfer_cb->Submit(nullptr));
    ASSERT_VK_SUCCESS(escher->vk_device().waitIdle());
    EXPECT_TRUE(escher->Cleanup());
    EXPECT_FALSE(transfer_pool->has_pending_command_buffers());
    EXPECT_FALSE(escher->NeedsCleanup());
  }
}

VK_TEST_F(CommandBufferTest, NeedsCleanupTracksPendingPipelineCacheData) {
  auto* env = test::EscherEnvironment::GetGlobalTestEnvironment();
  Escher local_escher(env->GetVulkanDevice());
  const vk::Device vk_device = local_escher.vk_device();

  // Minimal valid SPIR-V 1.0 compute shader: `layout(local_size_x = 1) in; void main() {}`.
  constexpr auto kWord = [](uint32_t count, uint32_t opcode) { return (count << 16u) | opcode; };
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
      kWord(2, kOpCapability),
      1u,  // Shader
      kWord(3, kOpMemoryModel),
      0u,
      1u,  // Logical, GLSL450
      kWord(5, kOpEntryPoint),
      5u,
      3u,
      0x6e69616du,
      0u,  // GLCompute, %3, "main"
      kWord(6, kOpExecutionMode),
      3u,
      17u,
      1u,
      1u,
      1u,  // %3, LocalSize 1 1 1
      kWord(2, kOpTypeVoid),
      1u,  // %1 = void
      kWord(3, kOpTypeFunction),
      2u,
      1u,  // %2 = void()
      kWord(5, kOpFunction),
      1u,
      3u,
      0u,
      2u,  // %3 = fn None %2 -> %1
      kWord(2, kOpLabel),
      4u,  // %4
      kWord(1, kOpReturn),
      kWord(1, kOpFunctionEnd),
  };

  vk::ShaderModuleCreateInfo module_info({}, kNoopComputeSpirv.size() * sizeof(uint32_t),
                                         kNoopComputeSpirv.data());
  vk::ShaderModule shader_module =
      ESCHER_CHECKED_VK_RESULT(vk_device.createShaderModule(module_info));
  auto destroy_module = fit::defer([&] { vk_device.destroyShaderModule(shader_module); });

  vk::PipelineLayout pipeline_layout =
      ESCHER_CHECKED_VK_RESULT(vk_device.createPipelineLayout(vk::PipelineLayoutCreateInfo()));
  auto destroy_layout = fit::defer([&] { vk_device.destroyPipelineLayout(pipeline_layout); });

  vk::PipelineShaderStageCreateInfo stage_info({}, vk::ShaderStageFlagBits::eCompute, shader_module,
                                               "main");
  vk::ComputePipelineCreateInfo pipeline_info({}, stage_info, pipeline_layout);

  // Without a store callback, building a pipeline leaves both flags false.
  local_escher.set_pipeline_builder(std::make_unique<PipelineBuilder>(vk_device));
  EXPECT_FALSE(local_escher.pipeline_builder()->has_pending_pipeline_cache_data());
  EXPECT_FALSE(local_escher.NeedsCleanup());

  vk::Pipeline uncached_pipeline =
      local_escher.pipeline_builder()->BuildComputePipeline(pipeline_info, /*do_logging=*/false);
  auto destroy_uncached = fit::defer([&] { vk_device.destroyPipeline(uncached_pipeline); });
  ASSERT_TRUE(uncached_pipeline);
  EXPECT_FALSE(local_escher.pipeline_builder()->has_pending_pipeline_cache_data());
  EXPECT_FALSE(local_escher.NeedsCleanup());

  // With a store callback and no pending command buffers, building flips both flags true until
  // `Cleanup()` runs.
  local_escher.set_pipeline_builder(std::make_unique<PipelineBuilder>(
      vk_device, /*initial_cache_data=*/nullptr, /*initial_cache_data_size=*/0,
      [](const std::vector<uint8_t>&) {}));
  ASSERT_FALSE(local_escher.command_buffer_pool()->has_pending_command_buffers());
  if (auto* transfer_pool = local_escher.transfer_command_buffer_pool()) {
    ASSERT_FALSE(transfer_pool->has_pending_command_buffers());
  }
  ASSERT_FALSE(HasProtectedCommandBufferPool(&local_escher));
  EXPECT_FALSE(local_escher.pipeline_builder()->has_pending_pipeline_cache_data());
  EXPECT_FALSE(local_escher.NeedsCleanup());

  vk::Pipeline cached_pipeline =
      local_escher.pipeline_builder()->BuildComputePipeline(pipeline_info, /*do_logging=*/false);
  auto destroy_cached = fit::defer([&] { vk_device.destroyPipeline(cached_pipeline); });
  ASSERT_TRUE(cached_pipeline);
  EXPECT_TRUE(local_escher.pipeline_builder()->has_pending_pipeline_cache_data());
  EXPECT_TRUE(local_escher.NeedsCleanup());

  EXPECT_TRUE(local_escher.Cleanup());
  EXPECT_FALSE(local_escher.pipeline_builder()->has_pending_pipeline_cache_data());
  EXPECT_FALSE(local_escher.NeedsCleanup());
}

VK_TEST_F(CommandBufferTest, NeedsCleanupTracksProtectedCommandBufferPool) {
  auto escher = test::CreateEscherWithProtectedMemoryEnabled();
  if (!escher) {
    GTEST_SKIP();
  }

  ASSERT_FALSE(HasProtectedCommandBufferPool(escher.get()));
  EXPECT_FALSE(escher->NeedsCleanup());
  EXPECT_FALSE(HasProtectedCommandBufferPool(escher.get()));

  auto cb = CommandBuffer::NewForGraphics(escher.get(), /*use_protected_memory=*/true);
  EXPECT_TRUE(HasProtectedCommandBufferPool(escher.get()));
  EXPECT_FALSE(escher->command_buffer_pool()->has_pending_command_buffers());
  if (auto* transfer_pool = escher->transfer_command_buffer_pool()) {
    EXPECT_FALSE(transfer_pool->has_pending_command_buffers());
  }
  EXPECT_TRUE(escher->NeedsCleanup());

  ASSERT_TRUE(cb->Submit(nullptr));
  ASSERT_VK_SUCCESS(escher->vk_device().waitIdle());
  EXPECT_TRUE(escher->NeedsCleanup());
  EXPECT_TRUE(escher->Cleanup());
  EXPECT_FALSE(escher->NeedsCleanup());
}

class SequenceNumberTestResource : public Resource {
 public:
  static const ResourceTypeInfo kTypeInfo;
  const ResourceTypeInfo& type_info() const override { return kTypeInfo; }

  explicit SequenceNumberTestResource(ResourceManager* owner = nullptr) : Resource(owner) {}

  void UpdateSequenceNumber(uint64_t seq_num) const { KeepAlive(seq_num); }
};

const ResourceTypeInfo SequenceNumberTestResource::kTypeInfo("SequenceNumberTestResource",
                                                             ResourceType::kResource);

VK_TEST_F(CommandBufferTest, KeepAliveMonotonicallyAdvancesSequenceNumber) {
  auto escher = test::GetEscher();
  auto resource = fxl::MakeRefCounted<SequenceNumberTestResource>();
  EXPECT_EQ(0u, resource->sequence_number());

  resource->UpdateSequenceNumber(5);
  EXPECT_EQ(5u, resource->sequence_number());

  // Equal or lower sequence numbers must not regress `sequence_number()`.
  resource->UpdateSequenceNumber(5);
  EXPECT_EQ(5u, resource->sequence_number());
  resource->UpdateSequenceNumber(3);
  EXPECT_EQ(5u, resource->sequence_number());

  auto cb = CommandBuffer::NewForGraphics(escher, false);
  const uint64_t cb_seq = cb->sequence_number();
  auto cb_resource = fxl::MakeRefCounted<SequenceNumberTestResource>();
  cb->KeepAlive(cb_resource);
  EXPECT_EQ(cb_seq, cb_resource->sequence_number());

  cb_resource->UpdateSequenceNumber(cb_seq + 10);
  cb->KeepAlive(cb_resource);
  EXPECT_EQ(cb_seq + 10, cb_resource->sequence_number());

  EXPECT_TRUE(cb->Submit(nullptr));
}

TEST(ResourceSequenceNumberTest, ConcurrentKeepAliveAndSequenceNumberReads) {
  auto resource = fxl::MakeRefCounted<SequenceNumberTestResource>();
  constexpr uint64_t kMaxSeq = 10000;
  constexpr size_t kNumWriters = 4;
  constexpr size_t kNumReaders = 4;
  constexpr size_t kTotalThreads = kNumWriters + kNumReaders;

  std::atomic<size_t> ready_threads{0};
  std::atomic<bool> start{false};
  std::atomic<size_t> finished_writers{0};
  std::vector<std::thread> writers;
  std::vector<std::thread> readers;
  writers.reserve(kNumWriters);
  readers.reserve(kNumReaders);

  for (size_t w = 0; w < kNumWriters; ++w) {
    writers.emplace_back([&]() {
      ready_threads.fetch_add(1, std::memory_order_release);
      while (!start.load(std::memory_order_acquire)) {
        std::this_thread::yield();
      }
      for (uint64_t seq = 1; seq <= kMaxSeq; ++seq) {
        resource->UpdateSequenceNumber(seq);
        // Interleave a lower sequence number to verify it never regresses under concurrent
        // updates and reads.
        resource->UpdateSequenceNumber(seq - 1);
      }
      finished_writers.fetch_add(1, std::memory_order_release);
    });
  }

  for (size_t i = 0; i < kNumReaders; ++i) {
    readers.emplace_back([&]() {
      ready_threads.fetch_add(1, std::memory_order_release);
      while (!start.load(std::memory_order_acquire)) {
        std::this_thread::yield();
      }
      uint64_t prev = 0;
      while (finished_writers.load(std::memory_order_acquire) < kNumWriters) {
        uint64_t curr = resource->sequence_number();
        EXPECT_GE(curr, prev);
        EXPECT_LE(curr, kMaxSeq);
        prev = curr;
      }
      uint64_t final_seq = resource->sequence_number();
      EXPECT_GE(final_seq, prev);
      EXPECT_EQ(kMaxSeq, final_seq);
    });
  }

  while (ready_threads.load(std::memory_order_acquire) < kTotalThreads) {
    std::this_thread::yield();
  }
  start.store(true, std::memory_order_release);

  for (auto& writer : writers) {
    writer.join();
  }
  for (auto& reader : readers) {
    reader.join();
  }
  EXPECT_EQ(kMaxSeq, resource->sequence_number());
}

class CommandBufferValidationTest : public test::TestWithVkValidationLayer, public VulkanTester {
 protected:
  void SetUp() override {
    TestWithVkValidationLayer::SetUp();
    auto escher = test::GetEscher();
    EXPECT_VK_SUCCESS(escher->vk_device().waitIdle());
    EXPECT_TRUE(escher->Cleanup());
  }

  void TearDown() override {
    auto escher = test::GetEscher();
    EXPECT_VK_SUCCESS(escher->vk_device().waitIdle());
    EXPECT_TRUE(escher->Cleanup());
    TestWithVkValidationLayer::TearDown();
  }
};

VK_TEST_F(CommandBufferValidationTest, BeginRenderPassWithRenderArea) {
  auto escher = test::GetEscher();

  RenderPassInfo rp_info;
  rp_info.num_color_attachments = 1;
  rp_info.color_attachment_infos[0] = RenderPassInfo::AttachmentInfo{
      .format = vk::Format::eB8G8R8A8Unorm,
      .swapchain_layout = vk::ImageLayout::eColorAttachmentOptimal,
  };
  rp_info.clear_attachments = 1u;
  rp_info.store_attachments = 1u;
  rp_info.op_flags = RenderPassInfo::kOptimalColorLayoutOp;
  rp_info.clear_color[0].setFloat32({1.f, 0.f, 0.f, 1.f});

  auto render_pass = escher->render_pass_cache()->ObtainRenderPass(rp_info, true);
  ASSERT_TRUE(render_pass);
  const vk::Extent2D granularity = render_pass->render_area_granularity();
  const uint32_t gw = std::max(1u, granularity.width);
  const uint32_t gh = std::max(1u, granularity.height);
  const uint32_t tile_w = ((32u + gw - 1) / gw) * gw;
  const uint32_t tile_h = ((32u + gh - 1) / gh) * gh;
  const uint32_t fb_w = 4 * tile_w;
  const uint32_t fb_h = 4 * tile_h;

  TexturePtr color_tex = escher->NewAttachmentTexture(
      vk::Format::eB8G8R8A8Unorm, fb_w, fb_h, 1, vk::Filter::eNearest,
      vk::ImageUsageFlagBits::eTransferSrc | vk::ImageUsageFlagBits::eTransferDst);
  ASSERT_TRUE(color_tex);
  color_tex->image()->set_swapchain_layout(vk::ImageLayout::eColorAttachmentOptimal);
  rp_info.color_attachments[0] = color_tex;
  RenderPassInfo::InitRenderPassAttachmentInfosFromImages(&rp_info);
  render_pass = escher->render_pass_cache()->ObtainRenderPass(rp_info, true);
  ASSERT_TRUE(render_pass);

  auto framebuffer =
      fxl::MakeRefCounted<impl::Framebuffer>(escher->resource_recycler(), render_pass, rp_info);
  ASSERT_TRUE(framebuffer);

  auto cb = CommandBuffer::NewForGraphics(escher, false);

  // Pre-fill the attachment with solid blue so readback verifies that only the clipped
  // `renderArea` rectangles are cleared to red and pixels outside remain untouched.
  cb->ImageBarrier(color_tex->image(), vk::ImageLayout::eUndefined,
                   vk::ImageLayout::eTransferDstOptimal, vk::PipelineStageFlagBits::eTopOfPipe,
                   vk::AccessFlags(), vk::PipelineStageFlagBits::eTransfer,
                   vk::AccessFlagBits::eTransferWrite);
  const vk::ClearColorValue blue(std::array<float, 4>{0.f, 0.f, 1.f, 1.f});
  const vk::ImageSubresourceRange subresource_range(vk::ImageAspectFlagBits::eColor, 0, 1, 0, 1);
  cb->vk().clearColorImage(color_tex->image()->vk(), vk::ImageLayout::eTransferDstOptimal, &blue, 1,
                           &subresource_range);
  cb->ImageBarrier(
      color_tex->image(), vk::ImageLayout::eTransferDstOptimal,
      vk::ImageLayout::eColorAttachmentOptimal, vk::PipelineStageFlagBits::eTransfer,
      vk::AccessFlagBits::eTransferWrite, vk::PipelineStageFlagBits::eColorAttachmentOutput,
      vk::AccessFlagBits::eColorAttachmentRead | vk::AccessFlagBits::eColorAttachmentWrite);

  const vk::Viewport expected_viewport(0.0f, 0.0f, static_cast<float>(fb_w),
                                       static_cast<float>(fb_h), 0.0f, 1.0f);

  // 1. Negative-origin oversized rect must clip to `[0, 0) + (tile_w, tile_h)` while keeping
  // full-framebuffer viewport.
  cb->BeginRenderPass(framebuffer, vk::Rect2D({-16, -8}, {tile_w + 16, tile_h + 8}));
  EXPECT_EQ(VulkanTester::GetScissor(cb), vk::Rect2D({0, 0}, {tile_w, tile_h}));
  EXPECT_EQ(VulkanTester::GetViewport(cb), expected_viewport);
  cb->EndRenderPass();

  // 2. Right/bottom overflow must clip to `[3 * tile_w, 3 * tile_h) + (tile_w, tile_h)`.
  cb->BeginRenderPass(
      framebuffer, vk::Rect2D({static_cast<int32_t>(3 * tile_w), static_cast<int32_t>(3 * tile_h)},
                              {2 * tile_w, 2 * tile_h}));
  EXPECT_EQ(VulkanTester::GetScissor(cb),
            vk::Rect2D({static_cast<int32_t>(3 * tile_w), static_cast<int32_t>(3 * tile_h)},
                       {tile_w, tile_h}));
  EXPECT_EQ(VulkanTester::GetViewport(cb), expected_viewport);
  cb->EndRenderPass();

  // Read back the attachment to verify `vkBeginRenderPass()` actually clipped `renderArea`.
  const vk::DeviceSize num_bytes = static_cast<vk::DeviceSize>(fb_w) * fb_h * 4u;
  BufferPtr readback_buf = escher->buffer_cache()->NewHostBuffer(num_bytes);
  ASSERT_TRUE(readback_buf);
  cb->KeepAlive(readback_buf);
  cb->ImageBarrier(color_tex->image(), vk::ImageLayout::eColorAttachmentOptimal,
                   vk::ImageLayout::eTransferSrcOptimal,
                   vk::PipelineStageFlagBits::eColorAttachmentOutput,
                   vk::AccessFlagBits::eColorAttachmentWrite, vk::PipelineStageFlagBits::eTransfer,
                   vk::AccessFlagBits::eTransferRead);
  vk::BufferImageCopy region;
  region.bufferRowLength = fb_w;
  region.bufferImageHeight = fb_h;
  region.imageSubresource.aspectMask = vk::ImageAspectFlagBits::eColor;
  region.imageSubresource.layerCount = 1;
  region.imageExtent = vk::Extent3D(fb_w, fb_h, 1);
  cb->vk().copyImageToBuffer(color_tex->image()->vk(), vk::ImageLayout::eTransferSrcOptimal,
                             readback_buf->vk(), 1, &region);
  cb->BufferBarrier(readback_buf, vk::PipelineStageFlagBits::eTransfer,
                    vk::AccessFlagBits::eTransferWrite, vk::PipelineStageFlagBits::eHost,
                    vk::AccessFlagBits::eHostRead);

  EXPECT_TRUE(cb->Submit(nullptr));
  EXPECT_VK_SUCCESS(escher->vk_device().waitIdle());

  const uint8_t* pixels = readback_buf->host_ptr();
  ASSERT_NE(pixels, nullptr);
  constexpr std::array<uint8_t, 4> kBgraRed = {0, 0, 255, 255};
  constexpr std::array<uint8_t, 4> kBgraBlue = {255, 0, 0, 255};
  uint32_t cleared_mismatches = 0;
  uint32_t preserved_mismatches = 0;
  for (uint32_t y = 0; y < fb_h; ++y) {
    for (uint32_t x = 0; x < fb_w; ++x) {
      const size_t idx = (static_cast<size_t>(y) * fb_w + x) * 4u;
      const std::array<uint8_t, 4> px = {pixels[idx], pixels[idx + 1], pixels[idx + 2],
                                         pixels[idx + 3]};
      const bool in_cleared_area =
          (x < tile_w && y < tile_h) || (x >= 3 * tile_w && y >= 3 * tile_h);
      if (in_cleared_area) {
        if (px != kBgraRed) {
          ++cleared_mismatches;
        }
      } else {
        if (px != kBgraBlue) {
          ++preserved_mismatches;
        }
      }
    }
  }
  EXPECT_EQ(cleared_mismatches, 0U);
  EXPECT_EQ(preserved_mismatches, 0U);
}

}  // namespace
