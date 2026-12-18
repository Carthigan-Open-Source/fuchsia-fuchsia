// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/lib/escher/third_party/granite/vk/render_pass.h"

#include <gtest/gtest.h>

#include "src/ui/lib/escher/escher.h"
#include "src/ui/lib/escher/resources/resource_recycler.h"
#include "src/ui/lib/escher/test/common/gtest_escher.h"
#include "src/ui/lib/escher/test/common/vk/render_pass_test_utils.h"
#include "src/ui/lib/escher/vk/render_pass_info.h"
#include "src/ui/lib/escher/vk/texture.h"

namespace {
using namespace escher;

using RenderPassTest = test::TestWithVkValidationLayer;

constexpr vk::Format kColorFormat = vk::Format::eB8G8R8A8Unorm;

// The single-subpass render pass that `RenderPassInfo::InitRenderPassInfo()` builds for a swapchain
// color image clears the depth attachment. Its external dependency must make that clear wait for
// earlier render passes' depth tests, which reuse the same depth image.
VK_TEST_F(RenderPassTest, ClearedDepthAttachmentWaitsForEarlierDepthTests) {
  auto escher = test::GetEscher();
  const vk::Format depth_format = escher->device()->caps().GetMatchingDepthStencilFormat().value;

  RenderPassInfo info;
  RenderPassInfo::InitRenderPassInfo(
      &info,
      RenderPassInfo::AttachmentInfo{.format = kColorFormat,
                                     .swapchain_layout = vk::ImageLayout::eColorAttachmentOptimal},
      depth_format, /*msaa_format=*/vk::Format::eUndefined, /*sample_count=*/1,
      /*use_transient_depth_and_msaa=*/false);
  ASSERT_TRUE(info.op_flags & RenderPassInfo::kOptimalColorLayoutOp);
  ASSERT_TRUE(info.op_flags & RenderPassInfo::kClearDepthStencilOp);

  auto render_pass = fxl::MakeRefCounted<impl::RenderPass>(escher->resource_recycler(), info);
  const impl::RenderPass::CreateInfo& create_info = render_pass->create_info_for_test();

  ASSERT_EQ(create_info.attachments.size(), 2U);
  EXPECT_EQ(create_info.attachments[info.num_color_attachments].initialLayout,
            vk::ImageLayout::eUndefined);

  constexpr vk::PipelineStageFlags kDepthTestStages =
      vk::PipelineStageFlagBits::eEarlyFragmentTests |
      vk::PipelineStageFlagBits::eLateFragmentTests;
  const vk::SubpassDependency* external_to_0 =
      test::FindSubpassDependency(create_info, VK_SUBPASS_EXTERNAL, 0, kDepthTestStages);
  ASSERT_TRUE(external_to_0);
  // The depth attachment's synchronization is declared in its own dependency, separate from the
  // swapchain color attachment's.
  EXPECT_FALSE(external_to_0->srcStageMask & vk::PipelineStageFlagBits::eColorAttachmentOutput)
      << vk::to_string(external_to_0->srcStageMask);
  EXPECT_TRUE(test::ContainsAll(external_to_0->srcStageMask, kDepthTestStages))
      << vk::to_string(external_to_0->srcStageMask);
  EXPECT_TRUE(test::ContainsAll(external_to_0->dstStageMask, kDepthTestStages))
      << vk::to_string(external_to_0->dstStageMask);
  EXPECT_TRUE(test::ContainsAll(external_to_0->srcAccessMask,
                                vk::AccessFlags(vk::AccessFlagBits::eDepthStencilAttachmentWrite)))
      << vk::to_string(external_to_0->srcAccessMask);
  EXPECT_TRUE(test::ContainsAll(external_to_0->dstAccessMask,
                                vk::AccessFlagBits::eDepthStencilAttachmentWrite |
                                    vk::AccessFlagBits::eDepthStencilAttachmentRead))
      << vk::to_string(external_to_0->dstAccessMask);

  render_pass = nullptr;
  EXPECT_TRUE(escher->Cleanup());
}

// A loaded `kOptimalColorLayoutOp` color attachment keeps its contents, so it must start in
// `eColorAttachmentOptimal`, and ordering earlier writes is left to the caller: no external
// dependency waits on color-attachment output for it. The cleared depth attachment still gets an
// external dependency, which must not pick up color bits.
VK_TEST_F(RenderPassTest, LoadedOptimalColorAttachmentHasNoExternalColorDependency) {
  auto escher = test::GetEscher();
  const vk::Format depth_format = escher->device()->caps().GetMatchingDepthStencilFormat().value;

  RenderPassInfo info;
  info.num_color_attachments = 1;
  info.color_attachment_infos[0] = RenderPassInfo::AttachmentInfo{.format = kColorFormat};
  info.depth_stencil_attachment_info = RenderPassInfo::AttachmentInfo{.format = depth_format};
  info.load_attachments = 1u;
  info.store_attachments = 1u;
  info.op_flags = RenderPassInfo::kOptimalColorLayoutOp | RenderPassInfo::kClearDepthStencilOp |
                  RenderPassInfo::kOptimalDepthStencilLayoutOp;

  auto render_pass = fxl::MakeRefCounted<impl::RenderPass>(escher->resource_recycler(), info);
  const impl::RenderPass::CreateInfo& create_info = render_pass->create_info_for_test();

  ASSERT_EQ(create_info.attachments.size(), 2U);
  EXPECT_EQ(create_info.attachments[0].initialLayout, vk::ImageLayout::eColorAttachmentOptimal);

  // The cleared depth attachment's dependency must exist, so the loop below cannot pass vacuously.
  ASSERT_TRUE(test::FindSubpassDependency(create_info, VK_SUBPASS_EXTERNAL, 0));
  for (const vk::SubpassDependency& dependency : create_info.dependencies) {
    if (dependency.srcSubpass != VK_SUBPASS_EXTERNAL) {
      continue;
    }
    EXPECT_FALSE(dependency.srcStageMask & vk::PipelineStageFlagBits::eColorAttachmentOutput)
        << vk::to_string(dependency.srcStageMask);
    EXPECT_FALSE(dependency.srcAccessMask & vk::AccessFlagBits::eColorAttachmentWrite)
        << vk::to_string(dependency.srcAccessMask);
    EXPECT_FALSE(dependency.dstStageMask & vk::PipelineStageFlagBits::eColorAttachmentOutput)
        << vk::to_string(dependency.dstStageMask);
    EXPECT_FALSE(dependency.dstAccessMask & (vk::AccessFlagBits::eColorAttachmentRead |
                                             vk::AccessFlagBits::eColorAttachmentWrite))
        << vk::to_string(dependency.dstAccessMask);
  }

  render_pass = nullptr;
  EXPECT_TRUE(escher->Cleanup());
}

// A `kOptimalColorLayoutOp` color attachment that is neither cleared nor loaded (`eDontCare`)
// also discards its contents, so like a cleared one it must start in `eUndefined` and get an
// external dependency that orders its transition and writes after earlier color accesses.
VK_TEST_F(RenderPassTest, DontCareOptimalColorAttachmentWaitsForEarlierColorAccesses) {
  auto escher = test::GetEscher();

  RenderPassInfo info;
  info.num_color_attachments = 1;
  info.color_attachment_infos[0] = RenderPassInfo::AttachmentInfo{.format = kColorFormat};
  info.clear_attachments = 0u;
  info.load_attachments = 0u;
  info.op_flags = RenderPassInfo::kOptimalColorLayoutOp;

  auto render_pass = fxl::MakeRefCounted<impl::RenderPass>(escher->resource_recycler(), info);
  const impl::RenderPass::CreateInfo& create_info = render_pass->create_info_for_test();

  ASSERT_EQ(create_info.attachments.size(), 1U);
  EXPECT_EQ(create_info.attachments[0].loadOp, vk::AttachmentLoadOp::eDontCare);
  EXPECT_EQ(create_info.attachments[0].initialLayout, vk::ImageLayout::eUndefined);

  const vk::SubpassDependency* external_to_0 =
      test::FindSubpassDependency(create_info, VK_SUBPASS_EXTERNAL, 0);
  ASSERT_TRUE(external_to_0);
  constexpr vk::PipelineStageFlags kColorOutputStage =
      vk::PipelineStageFlagBits::eColorAttachmentOutput;
  EXPECT_TRUE(test::ContainsAll(external_to_0->srcStageMask, kColorOutputStage))
      << vk::to_string(external_to_0->srcStageMask);
  EXPECT_TRUE(test::ContainsAll(external_to_0->dstStageMask, kColorOutputStage))
      << vk::to_string(external_to_0->dstStageMask);
  EXPECT_TRUE(test::ContainsAll(external_to_0->srcAccessMask,
                                vk::AccessFlags(vk::AccessFlagBits::eColorAttachmentWrite)))
      << vk::to_string(external_to_0->srcAccessMask);
  EXPECT_TRUE(test::ContainsAll(
      external_to_0->dstAccessMask,
      vk::AccessFlagBits::eColorAttachmentRead | vk::AccessFlagBits::eColorAttachmentWrite))
      << vk::to_string(external_to_0->dstAccessMask);

  render_pass = nullptr;
  EXPECT_TRUE(escher->Cleanup());
}

// Without `kOptimalColorLayoutOp`, a non-loaded color attachment stays in `eGeneral` throughout
// (including its subpass references) and still gets an external dependency so its clear/writes
// wait for earlier color accesses.
VK_TEST_F(RenderPassTest, NonOptimalColorAttachmentWaitsForEarlierColorAccesses) {
  auto escher = test::GetEscher();

  RenderPassInfo info;
  info.num_color_attachments = 1;
  info.color_attachment_infos[0] = RenderPassInfo::AttachmentInfo{.format = kColorFormat};
  info.clear_attachments = 1u;
  info.load_attachments = 0u;
  info.op_flags = 0u;

  auto render_pass = fxl::MakeRefCounted<impl::RenderPass>(escher->resource_recycler(), info);
  const impl::RenderPass::CreateInfo& create_info = render_pass->create_info_for_test();

  ASSERT_EQ(create_info.attachments.size(), 1U);
  EXPECT_EQ(create_info.attachments[0].loadOp, vk::AttachmentLoadOp::eClear);
  EXPECT_EQ(create_info.attachments[0].initialLayout, vk::ImageLayout::eGeneral);
  EXPECT_EQ(create_info.attachments[0].finalLayout, vk::ImageLayout::eGeneral);
  ASSERT_EQ(render_pass->num_subpasses(), 1U);
  ASSERT_EQ(render_pass->GetColorAttachmentCountForSubpass(0), 1U);
  EXPECT_EQ(render_pass->GetColorAttachmentForSubpass(0, 0).layout, vk::ImageLayout::eGeneral);

  const vk::SubpassDependency* external_to_0 =
      test::FindSubpassDependency(create_info, VK_SUBPASS_EXTERNAL, 0);
  ASSERT_TRUE(external_to_0);
  constexpr vk::PipelineStageFlags kColorOutputStage =
      vk::PipelineStageFlagBits::eColorAttachmentOutput;
  EXPECT_TRUE(test::ContainsAll(external_to_0->srcStageMask, kColorOutputStage))
      << vk::to_string(external_to_0->srcStageMask);
  EXPECT_TRUE(test::ContainsAll(external_to_0->dstStageMask, kColorOutputStage))
      << vk::to_string(external_to_0->dstStageMask);
  EXPECT_TRUE(test::ContainsAll(external_to_0->srcAccessMask,
                                vk::AccessFlags(vk::AccessFlagBits::eColorAttachmentWrite)))
      << vk::to_string(external_to_0->srcAccessMask);
  EXPECT_TRUE(test::ContainsAll(
      external_to_0->dstAccessMask,
      vk::AccessFlagBits::eColorAttachmentRead | vk::AccessFlagBits::eColorAttachmentWrite))
      << vk::to_string(external_to_0->dstAccessMask);

  render_pass = nullptr;
  EXPECT_TRUE(escher->Cleanup());
}

// A loaded depth-stencil attachment keeps its contents, so it must start in the layout selected by
// `kOptimalDepthStencilLayoutOp`, and ordering earlier writes is left to the caller. With the color
// attachment also loaded, nothing needs an external dependency into subpass 0.
VK_TEST_F(RenderPassTest, LoadedDepthAttachmentHasNoExternalDependency) {
  auto escher = test::GetEscher();
  const vk::Format depth_format = escher->device()->caps().GetMatchingDepthStencilFormat().value;
  // `RenderPassInfo::LoadStoreOpsForDepthStencilAttachment()` inspects the image of a loaded
  // depth-stencil attachment, so this test needs a real one.
  TexturePtr depth_texture = escher->NewAttachmentTexture(depth_format, /*width=*/1, /*height=*/1,
                                                          /*sample_count=*/1, vk::Filter::eNearest);
  ASSERT_TRUE(depth_texture);

  RenderPassInfo info;
  info.num_color_attachments = 1;
  info.color_attachment_infos[0] = RenderPassInfo::AttachmentInfo{.format = kColorFormat};
  info.depth_stencil_attachment = depth_texture;
  info.depth_stencil_attachment_info.InitFromImage(depth_texture->image());
  info.load_attachments = 1u;
  info.store_attachments = 1u;
  info.op_flags = RenderPassInfo::kOptimalColorLayoutOp | RenderPassInfo::kLoadDepthStencilOp |
                  RenderPassInfo::kOptimalDepthStencilLayoutOp;

  auto render_pass = fxl::MakeRefCounted<impl::RenderPass>(escher->resource_recycler(), info);
  const impl::RenderPass::CreateInfo& create_info = render_pass->create_info_for_test();

  ASSERT_EQ(create_info.attachments.size(), 2U);
  EXPECT_EQ(create_info.attachments[info.num_color_attachments].initialLayout,
            vk::ImageLayout::eDepthStencilAttachmentOptimal);
  EXPECT_FALSE(test::FindSubpassDependency(create_info, VK_SUBPASS_EXTERNAL, 0));

  render_pass = nullptr;
  info.depth_stencil_attachment = nullptr;
  depth_texture = nullptr;
  EXPECT_TRUE(escher->Cleanup());
}

VK_TEST_F(RenderPassTest, CachesRenderAreaGranularity) {
  auto escher = test::GetEscher();

  RenderPassInfo info;
  info.num_color_attachments = 1;
  info.color_attachment_infos[0] = RenderPassInfo::AttachmentInfo{.format = kColorFormat};
  info.clear_attachments = 1u;
  info.store_attachments = 1u;
  info.op_flags = RenderPassInfo::kOptimalColorLayoutOp;

  auto render_pass = fxl::MakeRefCounted<impl::RenderPass>(escher->resource_recycler(), info);
  const vk::Extent2D granularity = render_pass->render_area_granularity();
  EXPECT_EQ(granularity, escher->vk_device().getRenderAreaGranularity(render_pass->vk()));
  EXPECT_GT(granularity.width, 0u);
  EXPECT_GT(granularity.height, 0u);

  render_pass = nullptr;
  EXPECT_TRUE(escher->Cleanup());
}

}  // namespace
