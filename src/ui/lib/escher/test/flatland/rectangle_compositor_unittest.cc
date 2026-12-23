// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/lib/escher/flatland/rectangle_compositor.h"

#include <array>
#include <cstring>
#include <optional>

#include <gtest/gtest.h>

#include "src/ui/lib/escher/defaults/default_shader_program_factory.h"
#include "src/ui/lib/escher/flatland/flatland_static_config.h"
#include "src/ui/lib/escher/impl/vulkan_utils.h"
#include "src/ui/lib/escher/renderer/batch_gpu_uploader.h"
#include "src/ui/lib/escher/renderer/buffer_cache.h"
#include "src/ui/lib/escher/renderer/frame.h"
#include "src/ui/lib/escher/renderer/render_funcs.h"
#include "src/ui/lib/escher/renderer/sampler_cache.h"
#include "src/ui/lib/escher/resources/resource.h"
#include "src/ui/lib/escher/resources/resource_manager.h"
#include "src/ui/lib/escher/test/common/gtest_escher.h"
#include "src/ui/lib/escher/test/common/readback_test.h"
#include "src/ui/lib/escher/test/common/vk/render_pass_test_utils.h"
#include "src/ui/lib/escher/test/common/vk/vk_debug_utils_message_callback_registry.h"
#include "src/ui/lib/escher/test/common/vk/vk_debug_utils_message_collector.h"
#include "src/ui/lib/escher/test/vk/vulkan_tester.h"
#include "src/ui/lib/escher/third_party/granite/vk/render_pass.h"
#include "src/ui/lib/escher/types/color.h"
#include "src/ui/lib/escher/types/color_histogram.h"
#include "src/ui/lib/escher/util/image_utils.h"
#include "src/ui/lib/escher/vk/gpu_allocator.h"
#include "src/ui/lib/escher/vk/image_factory.h"
#include "src/ui/lib/escher/vk/image_view.h"
#include "src/ui/lib/escher/vk/impl/framebuffer.h"
#include "src/ui/lib/escher/vk/texture.h"

namespace escher {

// Default 1x1 texture for Renderables with no texture.
TexturePtr CreateWhiteTexture(EscherWeakPtr escher, BatchGpuUploader* gpu_uploader) {
  FX_DCHECK(escher);
  uint8_t channels[4];
  channels[0] = channels[1] = channels[2] = channels[3] = 255;
  auto image = escher->NewRgbaImage(gpu_uploader, 1, 1, channels);
  return escher->NewTexture(std::move(image), vk::Filter::eNearest);
}

// 2x2 texture with white, red, green and blue pixels.
TexturePtr CreateFourColorTexture(EscherWeakPtr escher, BatchGpuUploader* gpu_uploader) {
  FX_DCHECK(escher);
  uint8_t channels[16] = {/*white*/ 255, 255, 255, 255, /*red*/ 255, 0, 0,   255,
                          /*green*/ 0,   255, 0,   255, /*blue*/ 0,  0, 255, 255};
  auto image = escher->NewRgbaImage(gpu_uploader, 2, 2, channels);
  return escher->NewTexture(std::move(image), vk::Filter::eNearest);
}

// WxH texture with red(top) and green(bottom) pixels.
TexturePtr CreateTwoColorTexture(EscherWeakPtr escher, BatchGpuUploader* gpu_uploader,
                                 uint32_t width, uint32_t height) {
  FX_DCHECK(escher);
  std::vector<uint8_t> channels;
  uint8_t red[4] = {255, 0, 0, 255};
  uint8_t green[4] = {0, 255, 0, 255};
  for (size_t y = 0; y < height; ++y) {
    for (size_t x = 0; x < width; ++x) {
      if (y < height / 2) {
        channels.insert(channels.end(), red, red + 4);
      } else {
        channels.insert(channels.end(), green, green + 4);
      }
    }
  }
  auto image = escher->NewRgbaImage(gpu_uploader, width, height, channels.data());
  return escher->NewTexture(std::move(image), vk::Filter::eLinear);
}

TexturePtr CreateDepthBuffer(Escher* escher, const ImagePtr& output_image) {
  TexturePtr depth_buffer;
  RenderFuncs::ObtainDepthTexture(
      escher, output_image->use_protected_memory(), output_image->info(),
      escher->device()->caps().GetMatchingDepthStencilFormat().value, depth_buffer);
  return depth_buffer;
}

// Extends ReadbackTest to allow for quick testing of RectangleCompositor. Every test expects zero
// Vulkan validation errors and warnings. Like `TestWithVkValidationLayer::TearDown()`, performance
// warnings are logged rather than failing the test, because they vary across GPUs, drivers, and
// validation-layer versions (for example, on `ReadbackTest`'s blits and `eAllCommands` barriers).
class RectangleCompositorTest : public ReadbackTest {
 protected:
  RectangleCompositorTest()
      : vk_debug_utils_message_callback_registry_(
            VK_TESTS_SUPPRESSED()
                ? nullptr
                : test::EscherEnvironment::GetGlobalTestEnvironment()->GetVulkanInstance(),
            std::make_optional<VulkanInstance::DebugUtilsMessengerCallback>(
                test::impl::VkDebugUtilsMessageCollector::HandleDebugUtilsMessage,
                &vk_debug_utils_message_collector_),
            {}) {}

  // Used by the `EXPECT_NO_VULKAN_VALIDATION_*()` macros.
  test::impl::VkDebugUtilsMessageCollector& vk_debug_utils_message_collector() {
    return vk_debug_utils_message_collector_;
  }

  // |ReadbackTest|
  void SetUp() override {
    vk_debug_utils_message_callback_registry_.RegisterDebugUtilsMessengerCallbacks();
    ReadbackTest::SetUp();
    ren_ = std::make_unique<RectangleCompositor>(escher()->GetWeakPtr());
    frame_setup();
    auto gpu_uploader =
        std::make_shared<escher::BatchGpuUploader>(escher(), frame_data_.frame->frame_number());
    auto cmd_buf = frame_data_.frame->cmds();
    auto upload_semaphore = escher::Semaphore::New(escher()->vk_device());
    gpu_uploader->AddSignalSemaphore(upload_semaphore);

    default_texture_ = CreateWhiteTexture(escher(), gpu_uploader.get());
    cmd_buf->AddWaitSemaphore(std::move(upload_semaphore),
                              vk::PipelineStageFlagBits::eVertexInput |
                                  vk::PipelineStageFlagBits::eFragmentShader |
                                  vk::PipelineStageFlagBits::eColorAttachmentOutput |
                                  vk::PipelineStageFlagBits::eTransfer);

    gpu_uploader->Submit();
    frame_data_.frame->EndFrame(SemaphorePtr(), []() {});
  }

  // |ReadbackTest|
  void TearDown() override {
    frame_data_.frame->EndFrame(SemaphorePtr(), []() {});
    // `ReadbackTest::TearDown()` resets `escher()`, so keep a pointer for the checks below.
    auto escher = test::GetEscher();
    // Release the test's resources before checking, so validation also covers their destruction.
    default_texture_ = nullptr;
    frame_data_ = {};
    ren_.reset();
    ReadbackTest::TearDown();
    // Waiting for idle first makes the validation layer report on all submitted work.
    EXPECT_VK_SUCCESS(escher->vk_device().waitIdle());
    EXPECT_TRUE(escher->Cleanup());
    EXPECT_NO_VULKAN_VALIDATION_ERRORS();
    EXPECT_NO_VULKAN_VALIDATION_WARNINGS();
    if (vk_debug_utils_message_collector().PrintDebugUtilsMessagesWithFlags(
            vk::DebugUtilsMessageSeverityFlagBitsEXT::eWarning,
            vk::DebugUtilsMessageTypeFlagBitsEXT::ePerformance, __FILE__, __LINE__)) {
      FX_LOGS(WARNING) << "Performance warning occurred in test, see above for details.";
    }
    vk_debug_utils_message_callback_registry_.DeregisterDebugUtilsMessengerCallbacks();
  }

  // Sets up the environment.
  void frame_setup() { frame_data_ = NewFrame(vk::ImageLayout::eColorAttachmentOptimal); }

  impl::FramebufferPtr CreateFramebuffer(const TexturePtr& depth_texture,
                                         bool apply_color_conversion = false) {
    if (apply_color_conversion) {
      return ren_->CreateColorConversionFramebuffer(ImageView::New(frame_data_.color_attachment),
                                                    depth_texture);
    }
    return ren_->CreateFramebuffer(ImageView::New(frame_data_.color_attachment), depth_texture);
  }

  escher::RectangleCompositor* renderer() const { return ren_.get(); }

 public:
  std::unique_ptr<escher::RectangleCompositor> ren_;

  // Frame environment variables.
  ReadbackTest::FrameData frame_data_;

  // Default texture;
  TexturePtr default_texture_;

  // Common colors used between tests.
  static constexpr ColorBgra kWhite = ColorBgra(255, 255, 255, 255);
  static constexpr ColorBgra kRed = ColorBgra(255, 0, 0, 255);
  static constexpr ColorBgra kGreen = ColorBgra(0, 255, 0, 255);
  static constexpr ColorBgra kBlue = ColorBgra(0, 0, 255, 255);
  static constexpr ColorBgra kBlack = ColorBgra(0, 0, 0, 0);
  // `ReadbackTest::NewFrame()` pre-blits opaque black `{0, 0, 0, 255}` across the color
  // attachment, distinct from `RectangleCompositor`'s transparent black clear `{0, 0, 0, 0}`.
  static constexpr ColorBgra kUntouchedBlack = ColorBgra(0, 0, 0, 255);

 protected:
  static ColorBgra ReadPixel(const std::vector<uint8_t>& bytes, uint32_t x, uint32_t y) {
    const size_t idx = (static_cast<size_t>(y) * kFramebufferWidth + x) * kFramebufferBytesPerPixel;
    // `ColorBgra` stores `{b, g, r, a}` in memory while its constructor takes `(r, g, b, a)`.
    return ColorBgra(bytes[idx + 2], bytes[idx + 1], bytes[idx], bytes[idx + 3]);
  }

  static vk::Rect2D AlignedInteriorArea(vk::Extent2D granularity) {
    const uint32_t gw = std::max(1u, granularity.width);
    const uint32_t gh = std::max(1u, granularity.height);
    const uint32_t x = ((128u + gw - 1) / gw) * gw;
    const uint32_t y = ((128u + gh - 1) / gh) * gh;
    const uint32_t w = std::min(kFramebufferWidth - x, ((128u + gw - 1) / gw) * gw);
    const uint32_t h = std::min(kFramebufferHeight - y, ((128u + gh - 1) / gh) * gh);
    return vk::Rect2D({static_cast<int32_t>(x), static_cast<int32_t>(y)}, {w, h});
  }

 private:
  test::impl::VkDebugUtilsMessageCollector vk_debug_utils_message_collector_;
  test::impl::VkDebugUtilsMessengerCallbackRegistry vk_debug_utils_message_callback_registry_;
};

// Render a single renderable using the RectangleCompositor. It should
// render as a single white rectangle.
VK_TEST_F(RectangleCompositorTest, SingleRenderableTest) {
  frame_setup();
  EXPECT_TRUE(ren_);

  Rectangle2D rectangle(vec2(150, 200), vec2(100, 300));
  RectangleCompositor::ColorData color_data(vec4(1), RectangleCompositor::Opacity::Opaque);

  auto cmd_buf = frame_data_.frame->cmds();
  auto depth_texture = CreateDepthBuffer(escher().get(), frame_data_.color_attachment);
  auto framebuffer = CreateFramebuffer(depth_texture);
  ren_->DrawBatch(cmd_buf, {rectangle}, {default_texture_}, {color_data}, framebuffer);

  auto bytes = ReadbackFromColorAttachment(frame_data_.frame,
                                           frame_data_.color_attachment->swapchain_layout(),
                                           vk::ImageLayout::eColorAttachmentOptimal);

  const ColorHistogram<ColorBgra> histogram(bytes.data(), kFramebufferWidth * kFramebufferHeight);
  constexpr ColorBgra kWhite(255, 255, 255, 255);
  constexpr ColorBgra kBlack(0, 0, 0, 0);
  EXPECT_EQ(2U, histogram.size());
  EXPECT_EQ(histogram[kWhite], 30000U);  // 100x300.
  EXPECT_EQ(histogram[kBlack], (512U * 512U - 30000U));
}

// Render a single full-screen renderable with a texture that has 4 colors.
VK_TEST_F(RectangleCompositorTest, SimpleTextureTest) {
  frame_setup();

  auto gpu_uploader =
      std::make_shared<escher::BatchGpuUploader>(escher(), frame_data_.frame->frame_number());
  EXPECT_TRUE(gpu_uploader);
  EXPECT_TRUE(ren_);

  auto texture = CreateFourColorTexture(escher(), gpu_uploader.get());
  gpu_uploader->Submit();

  Rectangle2D rectangle(vec2(0, 0), vec2(512, 512));
  RectangleCompositor::ColorData color_data(vec4(1), RectangleCompositor::Opacity::Opaque);

  auto cmd_buf = frame_data_.frame->cmds();
  auto depth_texture = CreateDepthBuffer(escher().get(), frame_data_.color_attachment);
  auto framebuffer = CreateFramebuffer(depth_texture);
  ren_->DrawBatch(cmd_buf, {rectangle}, {texture}, {color_data}, framebuffer);

  auto bytes = ReadbackFromColorAttachment(frame_data_.frame,
                                           frame_data_.color_attachment->swapchain_layout(),
                                           vk::ImageLayout::eColorAttachmentOptimal);

  const ColorHistogram<ColorBgra> histogram(bytes.data(), kFramebufferWidth * kFramebufferHeight);

  constexpr uint32_t num_pixels = 512 * 512 / 4;
  EXPECT_EQ(4U, histogram.size());
  EXPECT_EQ(histogram[kWhite], num_pixels);
  EXPECT_EQ(histogram[kRed], num_pixels);
  EXPECT_EQ(histogram[kGreen], num_pixels);
  EXPECT_EQ(histogram[kBlue], num_pixels);
  EXPECT_EQ(histogram[kBlack], 0U);
}

// Render a single full-screen renderable with a texture that has 2 colors.
VK_TEST_F(RectangleCompositorTest, TwoColorTextureTest) {
  frame_setup();

  auto gpu_uploader =
      std::make_shared<escher::BatchGpuUploader>(escher(), frame_data_.frame->frame_number());
  EXPECT_TRUE(gpu_uploader);
  EXPECT_TRUE(ren_);

  auto texture =
      CreateTwoColorTexture(escher(), gpu_uploader.get(), kFramebufferWidth, kFramebufferHeight);
  gpu_uploader->Submit();

  Rectangle2D rectangle(vec2(0, 0), vec2(kFramebufferWidth, kFramebufferHeight));
  RectangleCompositor::ColorData color_data(vec4(1), RectangleCompositor::Opacity::Opaque);

  auto cmd_buf = frame_data_.frame->cmds();
  auto depth_texture = CreateDepthBuffer(escher().get(), frame_data_.color_attachment);
  auto framebuffer = CreateFramebuffer(depth_texture);
  ren_->DrawBatch(cmd_buf, {rectangle}, {texture}, {color_data}, framebuffer);

  auto bytes = ReadbackFromColorAttachment(frame_data_.frame,
                                           frame_data_.color_attachment->swapchain_layout(),
                                           vk::ImageLayout::eColorAttachmentOptimal);

  const ColorHistogram<ColorBgra> histogram(bytes.data(), kFramebufferWidth * kFramebufferHeight);

  constexpr uint32_t num_pixels = kFramebufferWidth * kFramebufferHeight / 2;
  EXPECT_EQ(histogram[kRed], num_pixels);
  EXPECT_EQ(histogram[kGreen], num_pixels);
  EXPECT_EQ(2U, histogram.size());
}

// Render with color conversion applied.
VK_TEST_F(RectangleCompositorTest, ColorConversionTest) {
  frame_setup();

  auto gpu_uploader =
      std::make_shared<escher::BatchGpuUploader>(escher(), frame_data_.frame->frame_number());
  EXPECT_TRUE(gpu_uploader);
  EXPECT_TRUE(ren_);

  auto texture = CreateWhiteTexture(escher(), gpu_uploader.get());
  gpu_uploader->Submit();

  // Set the color conversion parameters.
  const glm::mat4 conversion_matrix(.288299, 0.052709, -0.257912, 0.00000, 0.711701, 0.947291,
                                    0.257912, 0.00000, 0.000000, -0.000000, 1.000000, 0.00000,
                                    0.000000, 0.000000, 0.00000, 1.00000);
  const glm::vec4 offsets(0);
  ren_->SetColorConversionParams({conversion_matrix, offsets, offsets});

  Rectangle2D rectangle(vec2(0, 0), vec2(512, 512));
  RectangleCompositor::ColorData color_data(vec4(1), RectangleCompositor::Opacity::Opaque);

  auto cmd_buf = frame_data_.frame->cmds();
  auto depth_texture = CreateDepthBuffer(escher().get(), frame_data_.color_attachment);
  auto framebuffer = CreateFramebuffer(depth_texture, /*apply_color_conversion=*/true);
  ren_->DrawBatch(cmd_buf, {rectangle}, {texture}, {color_data}, framebuffer);

  auto bytes = ReadbackFromColorAttachment(frame_data_.frame,
                                           frame_data_.color_attachment->swapchain_layout(),
                                           vk::ImageLayout::eColorAttachmentOptimal);

  const ColorHistogram<ColorBgra> histogram(bytes.data(), kFramebufferWidth * kFramebufferHeight);

  // Calculate expected color.
  auto expected_color_float = conversion_matrix * glm::vec4(1, 1, 1, 1);
  ColorBgra expected_color = {static_cast<uint8_t>(std::max(expected_color_float.x * 255, 0.f)),
                              static_cast<uint8_t>(std::max(expected_color_float.y * 255, 0.f)),
                              static_cast<uint8_t>(std::max(expected_color_float.z * 255, 0.f)),
                              static_cast<uint8_t>(std::max(expected_color_float.w * 255, 0.f))};

  constexpr uint32_t num_pixels = 512 * 512;
  EXPECT_EQ(1U, histogram.size());
  EXPECT_EQ(histogram[expected_color], num_pixels);

  // Reset compositor.
  ren_->SetColorConversionParams({glm::mat4(1), glm::vec4(0), glm::vec4(0)});
}

// Tests that transient images can be shared between color-conversion framebuffers.
VK_TEST_F(RectangleCompositorTest, ColorConversionTransientImageSharingTest) {
  frame_setup();

  auto depth_texture1 = CreateDepthBuffer(escher().get(), frame_data_.color_attachment);
  auto fb1 = ren_->CreateColorConversionFramebuffer(ImageView::New(frame_data_.color_attachment),
                                                    depth_texture1);
  ASSERT_TRUE(fb1);
  auto transient1 = RectangleCompositor::GetTransientImage(fb1);
  ASSERT_TRUE(transient1);

  // A second target with the same parameters can share transient1.
  EXPECT_TRUE(
      RectangleCompositor::CanShareTransientImage(transient1, frame_data_.color_attachment));

  auto depth_texture2 = CreateDepthBuffer(escher().get(), frame_data_.color_attachment);
  auto fb2 = ren_->CreateColorConversionFramebuffer(ImageView::New(frame_data_.color_attachment),
                                                    depth_texture2, transient1);
  ASSERT_TRUE(fb2);
  auto transient2 = RectangleCompositor::GetTransientImage(fb2);
  EXPECT_EQ(transient1, transient2);
}

// Verifies that two back-to-back color-conversion batches that share the same `transient_image`
// but render to different outputs, as different render targets do in `VkRenderer`, each produce
// only their own pixels.
VK_TEST_F(RectangleCompositorTest, SharedTransientImageBackToBackBatchesDoNotLeakPixels) {
  frame_setup();

  // A second output image for Batch 1, so that Batch 2 cannot overwrite Batch 1's output.
  ImageFactoryAdapter image_factory(escher()->gpu_allocator(), escher()->resource_recycler());
  ImagePtr output_image1 = image_utils::NewImage(
      &image_factory, kColorFormat, kColorSpace, kFramebufferWidth, kFramebufferHeight,
      vk::ImageUsageFlagBits::eColorAttachment | vk::ImageUsageFlagBits::eTransferSrc);
  ASSERT_TRUE(output_image1);
  output_image1->set_swapchain_layout(vk::ImageLayout::eColorAttachmentOptimal);

  auto depth_texture1 = CreateDepthBuffer(escher().get(), output_image1);
  auto fb1 = ren_->CreateColorConversionFramebuffer(ImageView::New(output_image1), depth_texture1);
  ASSERT_TRUE(fb1);
  auto transient1 = RectangleCompositor::GetTransientImage(fb1);
  ASSERT_TRUE(transient1);

  auto depth_texture2 = CreateDepthBuffer(escher().get(), frame_data_.color_attachment);
  auto fb2 = ren_->CreateColorConversionFramebuffer(ImageView::New(frame_data_.color_attachment),
                                                    depth_texture2, transient1);
  ASSERT_TRUE(fb2);
  ASSERT_EQ(RectangleCompositor::GetTransientImage(fb2), transient1);

  auto cmd_buf = frame_data_.frame->cmds();
  // The render pass expects swapchain-layout outputs to already be in `eColorAttachmentOptimal`.
  cmd_buf->ImageBarrier(
      output_image1, vk::ImageLayout::eUndefined, vk::ImageLayout::eColorAttachmentOptimal,
      vk::PipelineStageFlagBits::eTopOfPipe, vk::AccessFlags(),
      vk::PipelineStageFlagBits::eColorAttachmentOutput, vk::AccessFlagBits::eColorAttachmentWrite);
  ren_->SetColorConversionParams({glm::mat4(1), glm::vec4(0), glm::vec4(0)});

  // Batch 1 writes white to every pixel of `transient1`, and so of `output_image1`.
  Rectangle2D full_screen_rect(vec2(0, 0), vec2(kFramebufferWidth, kFramebufferHeight));
  RectangleCompositor::ColorData white_data(vec4(1, 1, 1, 1), RectangleCompositor::Opacity::Opaque);
  ren_->DrawBatch(cmd_buf, {full_screen_rect}, {default_texture_}, {white_data}, fb1);

  // Batch 2 only covers 100x300 pixels. A missing dependency can leak pixels in either direction
  // (Batch 1's white into Batch 2's output, or Batch 2's clear into Batch 1's output) only if the
  // GPU overlaps the two batches, so these checks catch it only on GPUs that do;
  // `ColorConversionRenderPassOrdersTransientImageAccesses` checks the dependencies on any GPU.
  Rectangle2D partial_rect(vec2(0, 0), vec2(100, 300));
  RectangleCompositor::ColorData green_data(vec4(0, 1, 0, 1), RectangleCompositor::Opacity::Opaque);
  ren_->DrawBatch(cmd_buf, {partial_rect}, {default_texture_}, {green_data}, fb2);

  auto bytes1 =
      ReadbackFromImage(frame_data_.frame, output_image1, vk::ImageLayout::eColorAttachmentOptimal,
                        vk::ImageLayout::eColorAttachmentOptimal);
  auto bytes2 = ReadbackFromColorAttachment(frame_data_.frame,
                                            frame_data_.color_attachment->swapchain_layout(),
                                            vk::ImageLayout::eColorAttachmentOptimal);

  const ColorHistogram<ColorBgra> histogram1(bytes1.data(), kNumFramebufferPixels);
  EXPECT_EQ(1U, histogram1.size());
  EXPECT_EQ(histogram1[kWhite], kNumFramebufferPixels);

  constexpr uint32_t kPartialPixels = 100U * 300U;
  const ColorHistogram<ColorBgra> histogram2(bytes2.data(), kNumFramebufferPixels);
  EXPECT_EQ(2U, histogram2.size());
  EXPECT_EQ(histogram2[kGreen], kPartialPixels);
  EXPECT_EQ(histogram2[kBlack], kNumFramebufferPixels - kPartialPixels);
}

// Verifies that when the same color-conversion framebuffer is reused across batches (where
// `transient_image` ends Batch 1 in `eShaderReadOnlyOptimal`), Batch 2's output contains only
// Batch 2's own pixels. On every GPU, this guards the per-batch clear and verifies that a second
// `BeginRenderPass()` accepts `transient_image` left in `eShaderReadOnlyOptimal` without a manual
// barrier. A missing dependency leaks pixels only on GPUs that overlap back-to-back batches;
// `ColorConversionRenderPassOrdersTransientImageAccesses` checks the dependencies on any GPU.
VK_TEST_F(RectangleCompositorTest, ReusedColorConversionFramebufferDoesNotLeakPixels) {
  frame_setup();

  auto depth_texture = CreateDepthBuffer(escher().get(), frame_data_.color_attachment);
  auto fb = CreateFramebuffer(depth_texture, /*apply_color_conversion=*/true);
  ASSERT_TRUE(fb);
  auto transient_image = RectangleCompositor::GetTransientImage(fb);
  ASSERT_TRUE(transient_image);

  ren_->SetColorConversionParams({glm::mat4(1), glm::vec4(0), glm::vec4(0)});
  auto cmd_buf = frame_data_.frame->cmds();

  // Batch 1: Full-screen red rectangle into `fb`.
  Rectangle2D full_screen_rect(vec2(0, 0), vec2(kFramebufferWidth, kFramebufferHeight));
  RectangleCompositor::ColorData red_data(vec4(1, 0, 0, 1), RectangleCompositor::Opacity::Opaque);
  ren_->DrawBatch(cmd_buf, {full_screen_rect}, {default_texture_}, {red_data}, fb);
  EXPECT_EQ(transient_image->layout(), vk::ImageLayout::eShaderReadOnlyOptimal);

  // Batch 2: Smaller (100x300) blue rectangle into the same `fb`.
  Rectangle2D partial_rect(vec2(0, 0), vec2(100, 300));
  RectangleCompositor::ColorData blue_data(vec4(0, 0, 1, 1), RectangleCompositor::Opacity::Opaque);
  ren_->DrawBatch(cmd_buf, {partial_rect}, {default_texture_}, {blue_data}, fb);
  EXPECT_EQ(transient_image->layout(), vk::ImageLayout::eShaderReadOnlyOptimal);

  auto bytes = ReadbackFromColorAttachment(frame_data_.frame,
                                           frame_data_.color_attachment->swapchain_layout(),
                                           vk::ImageLayout::eColorAttachmentOptimal);

  constexpr uint32_t kPartialPixels = 100U * 300U;
  const ColorHistogram<ColorBgra> histogram(bytes.data(), kNumFramebufferPixels);
  EXPECT_EQ(2U, histogram.size());
  EXPECT_EQ(histogram[kBlue], kPartialPixels);
  EXPECT_EQ(histogram[kBlack], kNumFramebufferPixels - kPartialPixels);
}

// Checks the dependencies the color-conversion render pass declares, so that a regression fails on
// any GPU, not only on GPUs that overlap back-to-back batches. Each batch's transition and clear of
// the transient color image must wait for earlier batches' color writes and subpass 1
// input-attachment reads of it; the depth attachment's transition and clear must wait for earlier
// depth-test accesses; and subpass 1 must see subpass 0's writes to the transient image.
VK_TEST_F(RectangleCompositorTest, ColorConversionRenderPassOrdersTransientImageAccesses) {
  frame_setup();

  auto depth_texture = CreateDepthBuffer(escher().get(), frame_data_.color_attachment);
  auto fb = CreateFramebuffer(depth_texture, /*apply_color_conversion=*/true);
  ASSERT_TRUE(fb);
  const impl::RenderPass::CreateInfo& create_info = fb->render_pass()->create_info_for_test();

  ASSERT_GT(create_info.attachments.size(), RectangleCompositor::kTransientTargetAttachmentIndex);
  EXPECT_EQ(
      create_info.attachments[RectangleCompositor::kTransientTargetAttachmentIndex].initialLayout,
      vk::ImageLayout::eUndefined);

  constexpr vk::PipelineStageFlags kColorOutputStage =
      vk::PipelineStageFlagBits::eColorAttachmentOutput;
  constexpr vk::PipelineStageFlags kDepthTestStages =
      vk::PipelineStageFlagBits::eEarlyFragmentTests |
      vk::PipelineStageFlagBits::eLateFragmentTests;

  // `eFragmentShader` and `eInputAttachmentRead` are not required here: `eColorAttachmentOutput` in
  // `srcStageMask` also covers the logically earlier `eFragmentShader` stage where earlier batches'
  // input-attachment reads run, and a write after a read needs no `srcAccessMask` bit.
  const vk::SubpassDependency* external_color_to_0 =
      test::FindSubpassDependency(create_info, VK_SUBPASS_EXTERNAL, 0, kColorOutputStage);
  ASSERT_TRUE(external_color_to_0);
  EXPECT_TRUE(test::ContainsAll(external_color_to_0->srcStageMask, kColorOutputStage))
      << vk::to_string(external_color_to_0->srcStageMask);
  EXPECT_TRUE(test::ContainsAll(external_color_to_0->srcAccessMask,
                                vk::AccessFlags(vk::AccessFlagBits::eColorAttachmentWrite)))
      << vk::to_string(external_color_to_0->srcAccessMask);
  EXPECT_TRUE(test::ContainsAll(
      external_color_to_0->dstAccessMask,
      vk::AccessFlagBits::eColorAttachmentRead | vk::AccessFlagBits::eColorAttachmentWrite))
      << vk::to_string(external_color_to_0->dstAccessMask);
  // The depth attachment's synchronization is declared in its own dependency, separate from the
  // color one.
  EXPECT_FALSE(external_color_to_0->dstStageMask & kDepthTestStages)
      << vk::to_string(external_color_to_0->dstStageMask);

  const vk::SubpassDependency* external_depth_to_0 =
      test::FindSubpassDependency(create_info, VK_SUBPASS_EXTERNAL, 0, kDepthTestStages);
  ASSERT_TRUE(external_depth_to_0);
  EXPECT_TRUE(test::ContainsAll(external_depth_to_0->srcStageMask, kDepthTestStages))
      << vk::to_string(external_depth_to_0->srcStageMask);
  EXPECT_TRUE(test::ContainsAll(external_depth_to_0->srcAccessMask,
                                vk::AccessFlags(vk::AccessFlagBits::eDepthStencilAttachmentWrite)))
      << vk::to_string(external_depth_to_0->srcAccessMask);
  EXPECT_TRUE(test::ContainsAll(external_depth_to_0->dstAccessMask,
                                vk::AccessFlagBits::eDepthStencilAttachmentRead |
                                    vk::AccessFlagBits::eDepthStencilAttachmentWrite))
      << vk::to_string(external_depth_to_0->dstAccessMask);
  EXPECT_FALSE(external_depth_to_0->srcStageMask & kColorOutputStage)
      << vk::to_string(external_depth_to_0->srcStageMask);

  const vk::SubpassDependency* subpass_0_to_1 = test::FindSubpassDependency(create_info, 0, 1);
  ASSERT_TRUE(subpass_0_to_1);
  EXPECT_TRUE(
      test::ContainsAll(subpass_0_to_1->srcStageMask,
                        vk::PipelineStageFlags(vk::PipelineStageFlagBits::eColorAttachmentOutput)))
      << vk::to_string(subpass_0_to_1->srcStageMask);
  EXPECT_TRUE(test::ContainsAll(subpass_0_to_1->srcAccessMask,
                                vk::AccessFlags(vk::AccessFlagBits::eColorAttachmentWrite)))
      << vk::to_string(subpass_0_to_1->srcAccessMask);
  EXPECT_TRUE(test::ContainsAll(subpass_0_to_1->dstStageMask,
                                vk::PipelineStageFlags(vk::PipelineStageFlagBits::eFragmentShader)))
      << vk::to_string(subpass_0_to_1->dstStageMask);
  EXPECT_TRUE(test::ContainsAll(subpass_0_to_1->dstAccessMask,
                                vk::AccessFlags(vk::AccessFlagBits::eInputAttachmentRead)))
      << vk::to_string(subpass_0_to_1->dstAccessMask);
}

// Render a single full-screen renderable with a texture that has 4 colors but
// with uv coordinates that make it so only one pixel is covering the renderable
// at a time, and test each one.
VK_TEST_F(RectangleCompositorTest, SimpleTextureNonStandardUVsTest) {
  frame_setup();

  auto gpu_uploader =
      std::make_shared<escher::BatchGpuUploader>(escher(), frame_data_.frame->frame_number());
  EXPECT_TRUE(gpu_uploader);
  EXPECT_TRUE(ren_);

  auto texture = CreateFourColorTexture(escher(), gpu_uploader.get());
  gpu_uploader->Submit();

  constexpr uint32_t num_pixels = 512 * 512;

  const uint32_t kNumColors = 4;
  ColorBgra colors[] = {kWhite, kRed, kGreen, kBlue};

  std::array<vec2, 4> uvs[] = {
      /*white*/ {vec2(0, 0), vec2(0.5, 0), vec2(0.5, 0.5), vec2(0, 0.5)},
      /*red*/ {vec2(0.5, 0), vec2(1.0, 0), vec2(1.0, 0.5), vec2(0.5, 0.5)},
      /*green*/ {vec2(0., 0.5), vec2(0.5, 0.5), vec2(0.5, 1.0), vec2(0, 1.0)},
      /*blue*/ {vec2(0.5, 0.5), vec2(1.0, 0.5), vec2(1.0, 1.0), vec2(0.5, 1.0)}};

  RectangleCompositor::ColorData color_data(vec4(1), RectangleCompositor::Opacity::Opaque);
  auto depth_texture = CreateDepthBuffer(escher().get(), frame_data_.color_attachment);
  auto framebuffer = CreateFramebuffer(depth_texture);
  for (uint32_t i = 0; i < kNumColors; i++) {
    auto cmd_buf = frame_data_.frame->cmds();

    Rectangle2D rectangle(vec2(0, 0), vec2(512, 512), uvs[i]);

    ren_->DrawBatch(cmd_buf, {rectangle}, {texture}, {color_data}, framebuffer);

    auto bytes = ReadbackFromColorAttachment(frame_data_.frame,
                                             frame_data_.color_attachment->swapchain_layout(),
                                             vk::ImageLayout::eColorAttachmentOptimal);

    const ColorHistogram<ColorBgra> histogram(bytes.data(), kFramebufferWidth * kFramebufferHeight);

    EXPECT_EQ(1U, histogram.size());
    EXPECT_EQ(histogram[colors[i]], num_pixels);
  }
}

// Render a single full-screen renderable that is rotated by 90 degrees
// and shifted so that it is half off the screen to the right. This should
// make it so that only 2 out of the 4 texture colors display, and those 2
// colors should be the proper colors post-rotation.
// Prerotation:
// | W R |
// | G B |
///
// Post rotation:
// | G W |
// | B R |
//
// When this post-rotation renderable is shifted to the right hand of the screen,
// only the green and blue colors should show.
VK_TEST_F(RectangleCompositorTest, RotatedTextureTest) {
  frame_setup();

  auto gpu_uploader =
      std::make_shared<escher::BatchGpuUploader>(escher(), frame_data_.frame->frame_number());
  EXPECT_TRUE(gpu_uploader);
  EXPECT_TRUE(ren_);

  auto texture = CreateFourColorTexture(escher(), gpu_uploader.get());
  gpu_uploader->Submit();

  Rectangle2D rectangle(vec2(kFramebufferWidth / 2, 0), vec2(kFramebufferWidth, kFramebufferHeight),
                        {vec2(0, 1), vec2(0, 0), vec2(1, 0), vec2(1, 1)});
  RectangleCompositor::ColorData color_data(vec4(1), RectangleCompositor::Opacity::Opaque);

  auto cmd_buf = frame_data_.frame->cmds();
  auto depth_texture = CreateDepthBuffer(escher().get(), frame_data_.color_attachment);
  auto framebuffer = CreateFramebuffer(depth_texture);
  ren_->DrawBatch(cmd_buf, {rectangle}, {texture}, {color_data}, framebuffer);

  auto bytes = ReadbackFromColorAttachment(frame_data_.frame,
                                           frame_data_.color_attachment->swapchain_layout(),
                                           vk::ImageLayout::eColorAttachmentOptimal);

  const ColorHistogram<ColorBgra> histogram(bytes.data(), kFramebufferWidth * kFramebufferHeight);

  constexpr uint32_t num_pixels_per_color = kFramebufferWidth * kFramebufferHeight / 4;

  // The three colors that should show are black (background), green and blue.
  EXPECT_EQ(3U, histogram.size());
  EXPECT_EQ(histogram[kWhite], 0U);
  EXPECT_EQ(histogram[kRed], 0U);
  EXPECT_EQ(histogram[kGreen], num_pixels_per_color);
  EXPECT_EQ(histogram[kBlue], num_pixels_per_color);
}

// Render 4 rectangles side by side, each one taking up
// 1/4 of the entire frame. There should be no black pixels
// and each rectangle should have the same exact number of
// pixels covered.
VK_TEST_F(RectangleCompositorTest, MultiRenderableTest) {
  frame_setup();
  EXPECT_TRUE(ren_);

  std::vector<Rectangle2D> rectangles;
  std::vector<RectangleCompositor::ColorData> color_datas;
  std::vector<TexturePtr> textures;
  vec4 colors[4] = {vec4{1, 0, 0, 1}, vec4(0, 1, 0, 1), vec4(0, 0, 1, 1), vec4(1, 1, 1, 1)};
  for (uint32_t i = 0; i < 4; i++) {
    Rectangle2D rectangle(vec2(128 * i, 0), vec2(128, 512));
    RectangleCompositor::ColorData color_data(colors[i], RectangleCompositor::Opacity::Opaque);

    rectangles.emplace_back(rectangle);
    color_datas.emplace_back(color_data);
    textures.emplace_back(default_texture_);
  }

  auto cmd_buf = frame_data_.frame->cmds();
  auto depth_texture = CreateDepthBuffer(escher().get(), frame_data_.color_attachment);
  auto framebuffer = CreateFramebuffer(depth_texture);
  ren_->DrawBatch(cmd_buf, rectangles, textures, color_datas, framebuffer);

  auto bytes = ReadbackFromColorAttachment(frame_data_.frame,
                                           frame_data_.color_attachment->swapchain_layout(),
                                           vk::ImageLayout::eColorAttachmentOptimal);

  const ColorHistogram<ColorBgra> histogram(bytes.data(), kFramebufferWidth * kFramebufferHeight);

  size_t pixels_per_color = 128 * 512;

  EXPECT_EQ(4U, histogram.size());
  EXPECT_EQ(histogram[kRed], pixels_per_color);
  EXPECT_EQ(histogram[kGreen], pixels_per_color);
  EXPECT_EQ(histogram[kBlue], pixels_per_color);

  EXPECT_EQ(histogram[kWhite], pixels_per_color);
  EXPECT_EQ(histogram[kBlack], 0U);
}

// This test makes sure that depth is taken into account when
// rendering rectangles. Rectangle depth is implicit, with later
// rectangles being higher up than earlier rectangles. So this test
// renders two renderables, directly on top of eachother, red then
// green. Since the green one is inserted second, it should cover the
// red one, which should not have any pixels rendered.
VK_TEST_F(RectangleCompositorTest, OverlapTest) {
  frame_setup();
  EXPECT_TRUE(ren_);

  std::vector<Rectangle2D> rectangles;
  std::vector<RectangleCompositor::ColorData> color_datas;
  std::vector<TexturePtr> textures;
  vec4 colors[2] = {vec4{1, 0, 0, 1}, vec4(0, 1, 0, 1)};
  for (uint32_t i = 0; i < 2; i++) {
    Rectangle2D rectangle(vec2(200, 200), vec2(100, 100));

    RectangleCompositor::ColorData color_data(colors[i], RectangleCompositor::Opacity::Opaque);

    rectangles.emplace_back(rectangle);
    color_datas.emplace_back(color_data);
    textures.emplace_back(default_texture_);
  }

  auto cmd_buf = frame_data_.frame->cmds();
  auto depth_texture = CreateDepthBuffer(escher().get(), frame_data_.color_attachment);
  auto framebuffer = CreateFramebuffer(depth_texture);
  ren_->DrawBatch(cmd_buf, rectangles, textures, color_datas, framebuffer);

  auto bytes = ReadbackFromColorAttachment(frame_data_.frame,
                                           frame_data_.color_attachment->swapchain_layout(),
                                           vk::ImageLayout::eColorAttachmentOptimal);

  const ColorHistogram<ColorBgra> histogram(bytes.data(), kFramebufferWidth * kFramebufferHeight);

  size_t pixels_per_color = 100 * 100;

  EXPECT_EQ(2U, histogram.size());
  EXPECT_EQ(histogram[kRed], 0U);
  EXPECT_EQ(histogram[kGreen], pixels_per_color);
  EXPECT_EQ(histogram[kBlack], 512U * 512U - pixels_per_color);
}

class RectangleCompositorParameterizedOpacityTest
    : public RectangleCompositorTest,
      public ::testing::WithParamInterface<RectangleCompositor::Opacity> {};

// This test makes sure that alpha-blending transparency works.
// It renders a blue rectangle with 0.6 alpha on top of an
// opaque red rectangle.
// It does this test *twice*, once with is_opaque turned off
// and one with it on. Transparency should only be applied when
// the flag is on, even if the RectangleRenderable color has an
// alpha that is < 1.0.
// TODO(43394): Add testing for multiple interleaved opaque and
// transparent rectangles.
VK_TEST_P(RectangleCompositorParameterizedOpacityTest, TransparencyTest) {
  frame_setup();
  EXPECT_TRUE(ren_);

  std::vector<Rectangle2D> rectangles;
  std::vector<RectangleCompositor::ColorData> color_datas;
  std::vector<TexturePtr> textures;
  const RectangleCompositor::Opacity opacity = GetParam();

  vec4 top_color = vec4(0, 0, 1, 0.6);
  if (opacity == RectangleCompositor::Opacity::Translucent) {
    top_color = vec4(0, 0, 0.6, 0.6);
  }
  vec4 colors[2] = {vec4{1, 0, 0, 1}, top_color};
  for (uint32_t i = 0; i < 2; i++) {
    Rectangle2D rectangle(vec2(200, 200), vec2(100, 100));
    RectangleCompositor::ColorData color_data(colors[i], opacity);

    rectangles.emplace_back(rectangle);
    color_datas.emplace_back(color_data);
    textures.emplace_back(default_texture_);
  }

  auto cmd_buf = frame_data_.frame->cmds();
  auto depth_texture = CreateDepthBuffer(escher().get(), frame_data_.color_attachment);
  auto framebuffer = CreateFramebuffer(depth_texture);
  ren_->DrawBatch(cmd_buf, rectangles, textures, color_datas, framebuffer);

  auto bytes = ReadbackFromColorAttachment(frame_data_.frame,
                                           frame_data_.color_attachment->swapchain_layout(),
                                           vk::ImageLayout::eColorAttachmentOptimal);

  const ColorHistogram<ColorBgra> histogram(bytes.data(), kFramebufferWidth * kFramebufferHeight);

  // On Fuchsia the above transparency operation results in kBlend,
  // but on LinuxHost it results in kBlend2. We check equality against
  // both so that the test is robust regardless of platform.
  constexpr ColorBgra kBlend(102, 0, 153, 255);
  constexpr ColorBgra kBlend2(102, 0, 152, 255);
  size_t pixels_per_color = 100 * 100;
  EXPECT_EQ(2U, histogram.size());
  EXPECT_EQ(histogram[kRed], 0U);
  EXPECT_EQ(histogram[kBlue], 0U);
  EXPECT_TRUE(histogram[kBlend] == pixels_per_color || histogram[kBlend2] == pixels_per_color);
  EXPECT_EQ(histogram[kBlack], 512U * 512U - pixels_per_color);
}

INSTANTIATE_TEST_SUITE_P(
    RectangleCompositorOpacity, RectangleCompositorParameterizedOpacityTest,
    ::testing::Values(RectangleCompositor::Opacity::Translucent,
                      RectangleCompositor::Opacity::NonPremultipliedTranslucent));

// Turn the transparency flag off and try rendering with transparency again. Now
// even though the color has transparency, it should still render as opaque.
VK_TEST_F(RectangleCompositorTest, TransparencyFlagOffTest) {
  frame_setup();
  EXPECT_TRUE(ren_);

  std::vector<Rectangle2D> rectangles;
  std::vector<RectangleCompositor::ColorData> color_datas;
  std::vector<TexturePtr> textures;

  vec4 colors[2] = {vec4{1, 0, 0, 1}, vec4(0, 0, 0.6, 0.6)};
  for (uint32_t i = 0; i < 2; i++) {
    Rectangle2D rectangle(vec2(200, 200), vec2(100, 100));
    RectangleCompositor::ColorData color_data(colors[i], RectangleCompositor::Opacity::Opaque);

    rectangles.emplace_back(rectangle);
    color_datas.emplace_back(color_data);
    textures.emplace_back(default_texture_);
  }

  auto cmd_buf = frame_data_.frame->cmds();
  auto depth_texture = CreateDepthBuffer(escher().get(), frame_data_.color_attachment);
  auto framebuffer = CreateFramebuffer(depth_texture);
  ren_->DrawBatch(cmd_buf, rectangles, textures, color_datas, framebuffer);

  auto bytes = ReadbackFromColorAttachment(frame_data_.frame,
                                           frame_data_.color_attachment->swapchain_layout(),
                                           vk::ImageLayout::eColorAttachmentOptimal);

  const ColorHistogram<ColorBgra> histogram2(bytes.data(), kFramebufferWidth * kFramebufferHeight);
  constexpr ColorBgra kBlue2(0, 0, 153, 153);
  constexpr ColorBgra kBlend(102, 0, 153, 255);
  constexpr ColorBgra kBlend2(102, 0, 152, 255);

  size_t pixels_per_color = 100 * 100;
  EXPECT_EQ(2U, histogram2.size());
  EXPECT_EQ(histogram2[kRed], 0U);
  EXPECT_EQ(histogram2[kBlue2], pixels_per_color);
  EXPECT_TRUE(histogram2[kBlend] == 0 && histogram2[kBlend2] == 0);
  EXPECT_EQ(histogram2[kBlack], 512U * 512U - pixels_per_color);
}

// Render 100 renderables.
VK_TEST_F(RectangleCompositorTest, StressTest) {
  frame_setup();
  EXPECT_TRUE(ren_);

  std::vector<Rectangle2D> rectangles;
  std::vector<RectangleCompositor::ColorData> color_datas;
  std::vector<TexturePtr> textures;
  uint32_t max_renderables = 100;
  for (uint32_t i = 0; i < max_renderables; i++) {
    Rectangle2D rectangle(vec2(i, 0), vec2(1, 1));
    RectangleCompositor::ColorData color_data(vec4(1, 0, 0, 1),
                                              RectangleCompositor::Opacity::Opaque);

    rectangles.emplace_back(rectangle);
    color_datas.emplace_back(color_data);
    textures.emplace_back(default_texture_);
  }

  auto cmd_buf = frame_data_.frame->cmds();
  auto depth_texture = CreateDepthBuffer(escher().get(), frame_data_.color_attachment);
  auto framebuffer = CreateFramebuffer(depth_texture);
  ren_->DrawBatch(cmd_buf, rectangles, textures, color_datas, framebuffer);

  auto bytes = ReadbackFromColorAttachment(frame_data_.frame,
                                           frame_data_.color_attachment->swapchain_layout(),
                                           vk::ImageLayout::eColorAttachmentOptimal);

  const ColorHistogram<ColorBgra> histogram(bytes.data(), kFramebufferWidth * kFramebufferHeight);

  EXPECT_EQ(2U, histogram.size());
  EXPECT_EQ(histogram[kRed], 100U);
  EXPECT_EQ(histogram[kBlack], 512U * 512U - 100U);
}

// Test to make sure that the image create info returned by the RectangleCompositor is
// AFBC compliant.
VK_TEST_F(RectangleCompositorTest, SetsAFBCCompatibleConstraints) {
  frame_setup();
  auto image_usage =
      RectangleCompositor::kRenderTargetUsageFlags | vk::ImageUsageFlagBits::eTransferSrc;
  auto vk_format = vk::Format::eB8G8R8A8Srgb;
  auto constraints = RectangleCompositor::GetDefaultImageConstraints(vk_format, image_usage);

  EXPECT_EQ(constraints.format, vk_format);
  EXPECT_EQ(constraints.mipLevels, 1U);
  EXPECT_EQ(constraints.arrayLayers, 1U);

  // https://developer.arm.com/documentation/101897/0300/Buffers-and-textures/AFBC-textures-for-Vulkan
  // In order to maintain ARM Framebuffer Compression (AFBC):
  // - VkSampleCountFlagBits must be VK_SAMPLE_COUNT_1_BIT.
  EXPECT_EQ(constraints.samples, vk::SampleCountFlagBits::e1);
  // - VkImageType must be VK_IMAGE_TYPE_2D.
  EXPECT_EQ(constraints.imageType, vk::ImageType::e2D);
  // - VkImageTiling must be VK_IMAGE_TILING_OPTIMAL.
  EXPECT_EQ(constraints.tiling, vk::ImageTiling::eOptimal);

  // VkImageUsageFlags must not contain:
  // - VK_IMAGE_USAGE_STORAGE_BIT
  EXPECT_FALSE(constraints.usage & vk::ImageUsageFlagBits::eStorage);
  // - VK_IMAGE_USAGE_TRANSIENT_ATTACHMENT_BIT
  EXPECT_FALSE(constraints.usage & vk::ImageUsageFlagBits::eTransientAttachment);
}

VK_TEST_F(RectangleCompositorTest, PartialRenderAreasEdgeStraddlingAndCulling) {
  frame_setup();
  ASSERT_TRUE(ren_);

  auto cmd_buf = frame_data_.frame->cmds();
  auto depth_texture = CreateDepthBuffer(escher().get(), frame_data_.color_attachment);
  auto framebuffer = CreateFramebuffer(depth_texture);
  const vk::Extent2D granularity = framebuffer->render_pass()->render_area_granularity();
  EXPECT_EQ(granularity,
            escher()->vk_device().getRenderAreaGranularity(framebuffer->render_pass()->vk()));
  const vk::Rect2D area = AlignedInteriorArea(granularity);
  const float rx = static_cast<float>(area.offset.x);
  const float ry = static_cast<float>(area.offset.y);
  const float rw = static_cast<float>(area.extent.width);
  const float rh = static_cast<float>(area.extent.height);

  // Four layers straddling each edge of `area`, one layer completely outside `area`, plus four
  // edge-touching layers exercising each strict inequality in `IntersectsRenderArea()`.
  const Rectangle2D left_straddle(vec2(rx - 32.f, ry + 16.f), vec2(48.f, 32.f));
  const Rectangle2D top_straddle(vec2(rx + 32.f, ry - 32.f), vec2(32.f, 48.f));
  const Rectangle2D right_straddle(vec2(rx + rw - 16.f, ry + 16.f), vec2(48.f, 32.f));
  const Rectangle2D bottom_straddle(vec2(rx + 32.f, ry + rh - 16.f), vec2(32.f, 48.f));
  const Rectangle2D off_area(vec2(0.f, 0.f), vec2(32.f, 32.f));
  const Rectangle2D left_touching(vec2(rx - 32.f, ry + 16.f), vec2(32.f, 32.f));
  const Rectangle2D right_touching(vec2(rx + rw, ry + 16.f), vec2(32.f, 32.f));
  const Rectangle2D top_touching(vec2(rx + 16.f, ry - 32.f), vec2(32.f, 32.f));
  const Rectangle2D bottom_touching(vec2(rx + 16.f, ry + rh), vec2(32.f, 32.f));

  const RectangleCompositor::ColorData red(vec4(1, 0, 0, 1), RectangleCompositor::Opacity::Opaque);
  const RectangleCompositor::ColorData green(vec4(0, 1, 0, 1),
                                             RectangleCompositor::Opacity::Opaque);
  const RectangleCompositor::ColorData blue(vec4(0, 0, 1, 1), RectangleCompositor::Opacity::Opaque);
  const RectangleCompositor::ColorData white(vec4(1, 1, 1, 1),
                                             RectangleCompositor::Opacity::Opaque);
  const RectangleCompositor::ColorData yellow(vec4(1, 1, 0, 1),
                                              RectangleCompositor::Opacity::Opaque);

  // Exercise the `std::initializer_list` overload forwarding `render_areas`.
  const std::array<vk::Rect2D, 1> render_areas = {area};
  ren_->DrawBatch(
      cmd_buf,
      {left_straddle, top_straddle, right_straddle, bottom_straddle, off_area, left_touching,
       right_touching, top_touching, bottom_touching},
      {default_texture_, default_texture_, default_texture_, default_texture_, default_texture_,
       default_texture_, default_texture_, default_texture_, default_texture_},
      {red, green, blue, white, yellow, yellow, yellow, yellow, yellow}, framebuffer, render_areas);
  // Only the 4 straddling layers intersect `area`; the off-area and 4 edge-touching layers must be
  // culled before issuing `Draw()`.
  EXPECT_EQ(VulkanTester::GetDrawCount(cmd_buf), 4U);

  auto bytes = ReadbackFromColorAttachment(frame_data_.frame,
                                           frame_data_.color_attachment->swapchain_layout(),
                                           vk::ImageLayout::eColorAttachmentOptimal);

  const uint32_t ux = static_cast<uint32_t>(area.offset.x);
  const uint32_t uy = static_cast<uint32_t>(area.offset.y);
  const uint32_t uw = area.extent.width;
  const uint32_t uh = area.extent.height;
  EXPECT_EQ(ReadPixel(bytes, ux + 8, uy + 32), kRed);
  EXPECT_EQ(ReadPixel(bytes, ux + 48, uy + 8), kGreen);
  EXPECT_EQ(ReadPixel(bytes, ux + uw - 8, uy + 32), kBlue);
  EXPECT_EQ(ReadPixel(bytes, ux + 48, uy + uh - 8), kWhite);
  EXPECT_EQ(ReadPixel(bytes, ux + uw / 2, uy + uh / 2), kBlack);

  // Zero pixels outside `area` may be written or cleared.
  uint32_t outside_modified = 0;
  for (uint32_t y = 0; y < kFramebufferHeight; ++y) {
    for (uint32_t x = 0; x < kFramebufferWidth; ++x) {
      if (x >= ux && x < ux + uw && y >= uy && y < uy + uh) {
        continue;
      }
      if (ReadPixel(bytes, x, y) != kUntouchedBlack) {
        ++outside_modified;
      }
    }
  }
  EXPECT_EQ(outside_modified, 0U);
}

VK_TEST_F(RectangleCompositorTest, PartialRenderAreasTranslucentAndDepthOrdering) {
  frame_setup();
  ASSERT_TRUE(ren_);

  auto cmd_buf = frame_data_.frame->cmds();
  auto depth_texture = CreateDepthBuffer(escher().get(), frame_data_.color_attachment);
  auto framebuffer = CreateFramebuffer(depth_texture);
  const vk::Extent2D granularity = framebuffer->render_pass()->render_area_granularity();
  EXPECT_EQ(granularity,
            escher()->vk_device().getRenderAreaGranularity(framebuffer->render_pass()->vk()));
  const vk::Rect2D area = AlignedInteriorArea(granularity);
  const float rx = static_cast<float>(area.offset.x);
  const float ry = static_cast<float>(area.offset.y);
  const float rw = static_cast<float>(area.extent.width);
  const float rh = static_cast<float>(area.extent.height);

  // Place off-area layers so dropping `z` stepping on culled layers in either pass breaks
  // depth ordering: normal depths are `red=6`, `blue=5`, `white=2`, `green=1`. Skipping opaque
  // culled `z += 1` shifts `red` to `4` (`blue=5 > 4` fails); skipping translucent culled
  // `z -= 1` shifts `blue` to `7` (`7 > 6` fails) and `green` to `3` (`3 > 2` fails).
  const std::vector<Rectangle2D> rectangles = {
      Rectangle2D(vec2(0.f, 0.f), vec2(32.f, 32.f)),               // [0] Off-area premult.
      Rectangle2D(vec2(0.f, 32.f), vec2(32.f, 32.f)),              // [1] Off-area straight.
      Rectangle2D(vec2(rx, ry), vec2(rw, rh)),                     // [2] In-area opaque red.
      Rectangle2D(vec2(rx, ry), vec2(rw, rh)),                     // [3] In-area premult blue.
      Rectangle2D(vec2(0.f, 64.f), vec2(32.f, 32.f)),              // [4] Off-area opaque.
      Rectangle2D(vec2(0.f, 96.f), vec2(32.f, 32.f)),              // [5] Off-area opaque.
      Rectangle2D(vec2(rx + rw * 0.5f, ry), vec2(rw * 0.5f, rh)),  // [6] In-area opaque white.
      Rectangle2D(vec2(rx, ry), vec2(rw, rh)),                     // [7] In-area straight green.
  };
  const std::vector<TexturePtr> textures(rectangles.size(), default_texture_);
  const std::vector<RectangleCompositor::ColorData> color_datas = {
      RectangleCompositor::ColorData(vec4(0, 0, 0.5f, 0.5f),
                                     RectangleCompositor::Opacity::Translucent),
      RectangleCompositor::ColorData(vec4(0, 1, 0, 0.5f),
                                     RectangleCompositor::Opacity::NonPremultipliedTranslucent),
      RectangleCompositor::ColorData(vec4(1, 0, 0, 1), RectangleCompositor::Opacity::Opaque),
      RectangleCompositor::ColorData(vec4(0, 0, 0.5f, 0.5f),
                                     RectangleCompositor::Opacity::Translucent),
      RectangleCompositor::ColorData(vec4(1, 1, 0, 1), RectangleCompositor::Opacity::Opaque),
      RectangleCompositor::ColorData(vec4(1, 1, 0, 1), RectangleCompositor::Opacity::Opaque),
      RectangleCompositor::ColorData(vec4(1, 1, 1, 1), RectangleCompositor::Opacity::Opaque),
      RectangleCompositor::ColorData(vec4(0, 1, 0, 0.5f),
                                     RectangleCompositor::Opacity::NonPremultipliedTranslucent),
  };

  const std::array<vk::Rect2D, 1> render_areas = {area};
  ren_->DrawBatch(cmd_buf, rectangles, textures, color_datas, framebuffer, render_areas);
  // Only the 4 in-area layers should be drawn; the 4 off-area layers must be culled.
  EXPECT_EQ(VulkanTester::GetDrawCount(cmd_buf), 4U);

  auto bytes = ReadbackFromColorAttachment(frame_data_.frame,
                                           frame_data_.color_attachment->swapchain_layout(),
                                           vk::ImageLayout::eColorAttachmentOptimal);

  const uint32_t ux = static_cast<uint32_t>(area.offset.x);
  const uint32_t uy = static_cast<uint32_t>(area.offset.y);
  const uint32_t uw = area.extent.width;
  const uint32_t uh = area.extent.height;

  // Left half: red (1,0,0,1) -> premult 50% blue (0.5,0,0.5,1) -> straight 50% green
  // (0.25,0.5,0.25,1) ~= (64, 128, 64, 255).
  const ColorBgra left_pixel = ReadPixel(bytes, ux + uw / 4, uy + uh / 2);
  EXPECT_NEAR(left_pixel.r, 64, 2);
  EXPECT_NEAR(left_pixel.g, 128, 2);
  EXPECT_NEAR(left_pixel.b, 64, 2);
  EXPECT_EQ(left_pixel.a, 255);

  // Right half: opaque white (depth 2) occludes behind blue (depth 5), then frontmost straight
  // 50% green (depth 1) blends over white -> (0.5, 1.0, 0.5, 1.0) ~= (128, 255, 128, 255).
  const ColorBgra right_pixel = ReadPixel(bytes, ux + (3 * uw) / 4, uy + uh / 2);
  EXPECT_NEAR(right_pixel.r, 128, 2);
  EXPECT_NEAR(right_pixel.g, 255, 2);
  EXPECT_NEAR(right_pixel.b, 128, 2);
  EXPECT_EQ(right_pixel.a, 255);

  // Pixels outside `area` remain untouched.
  EXPECT_EQ(ReadPixel(bytes, 16, 16), kUntouchedBlack);
  EXPECT_EQ(ReadPixel(bytes, 16, 48), kUntouchedBlack);
  EXPECT_EQ(ReadPixel(bytes, 16, 80), kUntouchedBlack);
  EXPECT_EQ(ReadPixel(bytes, 16, 112), kUntouchedBlack);
}

VK_TEST_F(RectangleCompositorTest, PartialRenderAreasZeroExtentAndClippedRects) {
  // Subcase 1: zero-extent and disjoint offscreen rects are skipped while the oversized rect is
  // clipped to framebuffer bounds without aborting or mis-clipping.
  {
    frame_setup();
    ASSERT_TRUE(ren_);

    auto cmd_buf = frame_data_.frame->cmds();
    auto depth_texture = CreateDepthBuffer(escher().get(), frame_data_.color_attachment);
    auto framebuffer = CreateFramebuffer(depth_texture);
    const vk::Extent2D granularity = framebuffer->render_pass()->render_area_granularity();
    const uint32_t gw = std::max(1u, granularity.width);
    const uint32_t gh = std::max(1u, granularity.height);
    const uint32_t rx = (384u / gw) * gw;
    const uint32_t ry = (384u / gh) * gh;

    const std::array<vk::Rect2D, 5> render_areas = {
        vk::Rect2D({0, 0}, {0, 64}),
        vk::Rect2D({0, 0}, {64, 0}),
        vk::Rect2D({600, 0}, {64, 64}),
        vk::Rect2D({-64, 0}, {32, 32}),
        vk::Rect2D({static_cast<int32_t>(rx), static_cast<int32_t>(ry)}, {256, 256}),
    };
    const Rectangle2D full_rect(vec2(0.f, 0.f), vec2(static_cast<float>(kFramebufferWidth),
                                                     static_cast<float>(kFramebufferHeight)));
    const RectangleCompositor::ColorData red(vec4(1, 0, 0, 1),
                                             RectangleCompositor::Opacity::Opaque);
    ren_->DrawBatch(cmd_buf, {full_rect}, {default_texture_}, {red}, framebuffer, render_areas);

    auto bytes = ReadbackFromColorAttachment(frame_data_.frame,
                                             frame_data_.color_attachment->swapchain_layout(),
                                             vk::ImageLayout::eColorAttachmentOptimal);
    const ColorHistogram<ColorBgra> histogram(bytes.data(), kFramebufferWidth * kFramebufferHeight);
    const uint32_t expected_red = (kFramebufferWidth - rx) * (kFramebufferHeight - ry);
    EXPECT_EQ(histogram.size(), 2U);
    EXPECT_EQ(histogram[kRed], expected_red);
    EXPECT_EQ(histogram[kUntouchedBlack], kFramebufferWidth * kFramebufferHeight - expected_red);
    frame_data_.frame->EndFrame(SemaphorePtr(), []() {});
  }

  // Subcase 2: a non-empty span containing only zero-extent and offscreen rects executes zero
  // render passes (unlike an empty span, which executes a full-framebuffer pass).
  {
    frame_setup();
    ASSERT_TRUE(ren_);

    auto cmd_buf = frame_data_.frame->cmds();
    auto depth_texture = CreateDepthBuffer(escher().get(), frame_data_.color_attachment);
    auto framebuffer = CreateFramebuffer(depth_texture);
    const std::array<vk::Rect2D, 2> only_invalid_areas = {
        vk::Rect2D({0, 0}, {0, 64}),
        vk::Rect2D({600, 0}, {64, 64}),
    };
    const Rectangle2D full_rect(vec2(0.f, 0.f), vec2(static_cast<float>(kFramebufferWidth),
                                                     static_cast<float>(kFramebufferHeight)));
    const RectangleCompositor::ColorData red(vec4(1, 0, 0, 1),
                                             RectangleCompositor::Opacity::Opaque);
    ren_->DrawBatch(cmd_buf, {full_rect}, {default_texture_}, {red}, framebuffer,
                    only_invalid_areas);

    auto bytes = ReadbackFromColorAttachment(frame_data_.frame,
                                             frame_data_.color_attachment->swapchain_layout(),
                                             vk::ImageLayout::eColorAttachmentOptimal);
    const ColorHistogram<ColorBgra> histogram(bytes.data(), kFramebufferWidth * kFramebufferHeight);
    EXPECT_EQ(histogram.size(), 1U);
    EXPECT_EQ(histogram[kRed], 0U);
    EXPECT_EQ(histogram[kUntouchedBlack], kFramebufferWidth * kFramebufferHeight);
  }
}

// Verifies that `SamplerCache::ObtainYuvSampler()` forwards `ycbcr_components` to
// `VkSamplerYcbcrConversionCreateInfo::components` and swaps R and B chroma during GPU sampling.
VK_TEST_F(RectangleCompositorTest, YuvSamplerComponentMappingSwapsChroma) {
  // Call `frame_setup()` before any `GTEST_SKIP()` so `TearDown()` ends a live frame.
  frame_setup();
  ASSERT_TRUE(ren_);

  constexpr vk::Format kYuvFormat = vk::Format::eG8B8R83Plane420Unorm;
  constexpr vk::ImageUsageFlags kYuvUsage =
      vk::ImageUsageFlagBits::eTransferDst | vk::ImageUsageFlagBits::eSampled;
  const vk::PhysicalDevice physical_device = escher()->vk_physical_device();
  const vk::FormatProperties format_props = physical_device.getFormatProperties(kYuvFormat);
  if (!escher()->allow_ycbcr() || !impl::IsYuvConversionSupported(physical_device, kYuvFormat) ||
      !(format_props.optimalTilingFeatures & vk::FormatFeatureFlagBits::eTransferDst) ||
      physical_device
              .getImageFormatProperties(kYuvFormat, vk::ImageType::e2D, vk::ImageTiling::eOptimal,
                                        kYuvUsage, vk::ImageCreateFlags{})
              .result != vk::Result::eSuccess) {
    GTEST_SKIP() << "3-plane 4:2:0 YCbCr sampling with transfer-dst not supported on this device.";
  }

  constexpr uint32_t kWidth = 64;
  constexpr uint32_t kHeight = 64;
  constexpr uint32_t kChromaWidth = kWidth / 2;
  constexpr uint32_t kChromaHeight = kHeight / 2;
  constexpr vk::DeviceSize kYBytes = vk::DeviceSize{kWidth} * kHeight;
  constexpr vk::DeviceSize kChromaBytes = vk::DeviceSize{kChromaWidth} * kChromaHeight;

  ImageInfo yuv_info;
  yuv_info.format = kYuvFormat;
  yuv_info.width = kWidth;
  yuv_info.height = kHeight;
  yuv_info.sample_count = 1;
  yuv_info.usage = kYuvUsage;
  yuv_info.memory_flags = vk::MemoryPropertyFlagBits::eDeviceLocal;
  yuv_info.color_space = ColorSpace::kRec709;
  ImagePtr yuv_image =
      escher()->gpu_allocator()->AllocateImage(escher()->resource_recycler(), yuv_info);
  ASSERT_TRUE(yuv_image);

  // Fill strictly in-range BT.709 values (Y = 128, plane 1 = 68, plane 2 = 224) whose raw
  // YCbCr-to-RGB values are positive in both orientations so `flat_main.frag`'s `pow(rgb, 2)`
  // never squares negative unclamped channels: identity yields R ~= 255 / B ~= 0, while
  // `{eB, eIdentity, eR, eIdentity}` swaps the chroma planes to yield R ~= 2 / B ~= 255.
  BufferPtr staging_buffer = escher()->buffer_cache()->NewHostBuffer(kYBytes + (2 * kChromaBytes));
  ASSERT_TRUE(staging_buffer);
  ASSERT_NE(staging_buffer->host_ptr(), nullptr);
  std::memset(staging_buffer->host_ptr(), 128, kYBytes);
  std::memset(staging_buffer->host_ptr() + kYBytes, 68, kChromaBytes);
  std::memset(staging_buffer->host_ptr() + kYBytes + kChromaBytes, 224, kChromaBytes);

  CommandBuffer* cmd_buf = frame_data_.frame->cmds();
  cmd_buf->BufferBarrier(staging_buffer, vk::PipelineStageFlagBits::eHost,
                         vk::AccessFlagBits::eHostWrite, vk::PipelineStageFlagBits::eTransfer,
                         vk::AccessFlagBits::eTransferRead);
  cmd_buf->ImageBarrier(yuv_image, vk::ImageLayout::eUndefined,
                        vk::ImageLayout::eTransferDstOptimal, vk::PipelineStageFlagBits::eTopOfPipe,
                        vk::AccessFlags(), vk::PipelineStageFlagBits::eTransfer,
                        vk::AccessFlagBits::eTransferWrite);

  const std::array<vk::BufferImageCopy, 3> regions = {
      vk::BufferImageCopy()
          .setBufferOffset(0)
          .setImageSubresource({vk::ImageAspectFlagBits::ePlane0, 0, 0, 1})
          .setImageExtent({kWidth, kHeight, 1}),
      vk::BufferImageCopy()
          .setBufferOffset(kYBytes)
          .setImageSubresource({vk::ImageAspectFlagBits::ePlane1, 0, 0, 1})
          .setImageExtent({kChromaWidth, kChromaHeight, 1}),
      vk::BufferImageCopy()
          .setBufferOffset(kYBytes + kChromaBytes)
          .setImageSubresource({vk::ImageAspectFlagBits::ePlane2, 0, 0, 1})
          .setImageExtent({kChromaWidth, kChromaHeight, 1}),
  };
  cmd_buf->vk().copyBufferToImage(staging_buffer->vk(), yuv_image->vk(),
                                  vk::ImageLayout::eTransferDstOptimal,
                                  static_cast<uint32_t>(regions.size()), regions.data());
  cmd_buf->ImageBarrier(
      yuv_image, vk::ImageLayout::eTransferDstOptimal, vk::ImageLayout::eShaderReadOnlyOptimal,
      vk::PipelineStageFlagBits::eTransfer, vk::AccessFlagBits::eTransferWrite,
      vk::PipelineStageFlagBits::eFragmentShader, vk::AccessFlagBits::eShaderRead);

  constexpr vk::ComponentMapping kYv12Swizzle{
      vk::ComponentSwizzle::eB, vk::ComponentSwizzle::eIdentity, vk::ComponentSwizzle::eR,
      vk::ComponentSwizzle::eIdentity};
  SamplerPtr identity_sampler = escher()->sampler_cache()->ObtainYuvSampler(
      kYuvFormat, vk::Filter::eNearest, ColorSpace::kRec709);
  SamplerPtr swizzled_sampler = escher()->sampler_cache()->ObtainYuvSampler(
      kYuvFormat, vk::Filter::eNearest, ColorSpace::kRec709, kYv12Swizzle);
  auto identity_texture = fxl::MakeRefCounted<Texture>(escher()->resource_recycler(),
                                                       std::move(identity_sampler), yuv_image);
  auto swizzled_texture = fxl::MakeRefCounted<Texture>(escher()->resource_recycler(),
                                                       std::move(swizzled_sampler), yuv_image);

  const Rectangle2D left_rect(vec2(0.f, 0.f), vec2(256.f, 512.f));
  const Rectangle2D right_rect(vec2(256.f, 0.f), vec2(256.f, 512.f));
  const RectangleCompositor::ColorData opaque_white(vec4(1.f),
                                                    RectangleCompositor::Opacity::Opaque);

  auto depth_texture = CreateDepthBuffer(escher().get(), frame_data_.color_attachment);
  auto framebuffer = CreateFramebuffer(depth_texture);
  ren_->DrawBatch(cmd_buf, {left_rect, right_rect}, {identity_texture, swizzled_texture},
                  {opaque_white, opaque_white}, framebuffer);

  const std::vector<uint8_t> bytes = ReadbackFromColorAttachment(
      frame_data_.frame, frame_data_.color_attachment->swapchain_layout(),
      vk::ImageLayout::eColorAttachmentOptimal);
  const ColorBgra identity_pixel = ReadPixel(bytes, 128, 256);
  const ColorBgra swizzled_pixel = ReadPixel(bytes, 384, 256);

  EXPECT_GT(identity_pixel.r, 200U);
  EXPECT_LT(identity_pixel.b, 20U);
  EXPECT_EQ(identity_pixel.a, 255U);

  EXPECT_LT(swizzled_pixel.r, 20U);
  EXPECT_GT(swizzled_pixel.b, 200U);
  EXPECT_EQ(swizzled_pixel.a, 255U);

  EXPECT_NEAR(identity_pixel.r, swizzled_pixel.b, 5);
  EXPECT_NEAR(identity_pixel.b, swizzled_pixel.r, 5);
}

}  // namespace escher
