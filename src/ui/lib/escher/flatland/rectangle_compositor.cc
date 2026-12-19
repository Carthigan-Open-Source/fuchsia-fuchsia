// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/lib/escher/flatland/rectangle_compositor.h"

#include <optional>

#include "src/ui/lib/escher/defaults/default_shader_program_factory.h"
#include "src/ui/lib/escher/escher.h"
#include "src/ui/lib/escher/impl/naive_image.h"
#include "src/ui/lib/escher/impl/vulkan_utils.h"
#include "src/ui/lib/escher/renderer/render_funcs.h"
#include "src/ui/lib/escher/resources/resource_recycler.h"
#include "src/ui/lib/escher/third_party/granite/vk/render_pass.h"
#include "src/ui/lib/escher/util/image_utils.h"
#include "src/ui/lib/escher/util/trace_macros.h"
#include "src/ui/lib/escher/vk/impl/framebuffer.h"
#include "src/ui/lib/escher/vk/impl/render_pass_cache.h"
#include "src/ui/lib/escher/vk/pipeline_builder.h"
#include "src/ui/lib/escher/vk/shader_program.h"
#include "src/ui/lib/escher/vk/texture.h"

#include "vulkan/vulkan_enums.hpp"

namespace escher {
const vk::ImageUsageFlags RectangleCompositor::kRenderTargetUsageFlags =
    vk::ImageUsageFlagBits::eColorAttachment;
const vk::ImageUsageFlags RectangleCompositor::kTextureUsageFlags =
    vk::ImageUsageFlagBits::eTransferSrc | vk::ImageUsageFlagBits::eSampled;

namespace {

static constexpr uint32_t kTransientTargetAttachmentIndex =
    RectangleCompositor::kTransientTargetAttachmentIndex;
static constexpr uint32_t kOutputTargetAttachmentIndex =
    RectangleCompositor::kOutputTargetAttachmentIndex;

// Helper function which factors out common code from the two InitRenderPassInfo() variants.
static void InitRenderPassInfoHelper(RenderPassInfo* rp,
                                     const RenderPassInfo::AttachmentInfo& transient_info,
                                     const RenderPassInfo::AttachmentInfo& output_info,
                                     const RenderPassInfo::AttachmentInfo& depth_stencil_info) {
  FX_DCHECK(output_info.sample_count == 1);

  rp->color_attachment_infos[kTransientTargetAttachmentIndex] = transient_info;
  rp->color_attachment_infos[kOutputTargetAttachmentIndex] = output_info;
  rp->depth_stencil_attachment_info = depth_stencil_info;

  {
    // We have one transient attachment, and one output attachment.
    rp->num_color_attachments = 2;

    // Clear the intermediate attachment. We don't need to store it.
    rp->clear_attachments = 1u << kTransientTargetAttachmentIndex;

    // Clear and store the output color attachment 1.
    rp->clear_attachments |= 1u << kOutputTargetAttachmentIndex;
    rp->store_attachments |= 1u << kOutputTargetAttachmentIndex;

    // Standard flags for a depth-testing render-pass that needs to first clear
    // the depth image.
    rp->op_flags = RenderPassInfo::kClearDepthStencilOp | RenderPassInfo::kOptimalColorLayoutOp |
                   RenderPassInfo::kOptimalDepthStencilLayoutOp;
    FX_DCHECK(depth_stencil_info.format != vk::Format::eUndefined);

    rp->clear_color[kTransientTargetAttachmentIndex].setFloat32({0.f, 0.f, 0.f, 0.f});
    rp->clear_color[kOutputTargetAttachmentIndex].setFloat32({0.f, 0.f, 0.f, 0.f});
  }

  // This is the subpass used to render the renderables. They render to a
  // transient image.
  RenderPassInfo::Subpass subpass = {.color_attachments = {kTransientTargetAttachmentIndex},
                                     .input_attachments = {},
                                     .resolve_attachments = {},
                                     .num_color_attachments = 1,
                                     .num_input_attachments = 0,
                                     .num_resolve_attachments = 0};

  // This is the subpass used to perform color conversion. The transient attachment
  // from subpass1 becomes the input attachment here, and then this subpass renders
  // out to the render target.
  RenderPassInfo::Subpass subpass2 = {.color_attachments = {kOutputTargetAttachmentIndex},
                                      .input_attachments = {kTransientTargetAttachmentIndex},
                                      .resolve_attachments = {},
                                      .num_color_attachments = 1,
                                      .num_input_attachments = 1,
                                      .num_resolve_attachments = 0};

  rp->subpasses.push_back(subpass);
  rp->subpasses.push_back(subpass2);

  // Make null the remaining color attachment slots we are not using.
  for (size_t i = rp->num_color_attachments; i < VulkanLimits::kNumColorAttachments; ++i) {
    rp->color_attachment_infos[i] = {};
    rp->color_attachments[i] = nullptr;
  }
}

// We need a render pass with two subpasses in order to apply color conversion.
// The first subpass renders each of the renderables to a transient framebuffer,
// and the second subpass reads in those transient values as input, and is used to
// compute color conversion as a post processing effect over the entire output
// framebuffer. Since color-conversion doesn't require knowledge of adjacent
// pixels, subpasses are a relatively straightforward way to handle it.
bool SetupColorConversionDualPass(RenderPassInfo* rp, vk::Rect2D render_area,
                                  ImageViewPtr transient_image_view, ImageViewPtr output_image_view,
                                  TexturePtr depth_texture) {
  FX_DCHECK(output_image_view);
  const auto& output_image = output_image_view->image();
  FX_DCHECK(output_image);
  FX_DCHECK(output_image->info().sample_count == 1);
  rp->render_area = render_area;

  RenderPassInfo::AttachmentInfo transient_info, output_info;
  RenderPassInfo::AttachmentInfo depth_stencil_info;
  if (output_image) {
    if (!output_image->is_swapchain_image()) {
      FX_LOGS(ERROR) << "SetupColorConversionDualPass(): Output image doesn't have valid "
                        "swapchain layout.";
      return false;
    }
    transient_info.InitFromImage(transient_image_view->image());
    output_info.InitFromImage(output_image);
  }

  depth_stencil_info.InitFromImage(depth_texture->image());

  InitRenderPassInfoHelper(rp, transient_info, output_info, depth_stencil_info);

  rp->color_attachments[kTransientTargetAttachmentIndex] = std::move(transient_image_view);
  rp->color_attachments[kOutputTargetAttachmentIndex] = std::move(output_image_view);
  rp->depth_stencil_attachment = std::move(depth_texture);
  return true;
}

// Draws a single rectangle at a particular depth value, z.
void DrawSingle(CommandBuffer* cmd_buf, const ShaderProgramPtr& program,
                const Rectangle2D& rectangle, const Texture* texture, const glm::vec4& color,
                float z) {
  TRACE_DURATION("gfx", "RectangleCompositor::DrawSingle");

  // Set the shader program to be used.
  const SamplerPtr& sampler = texture->sampler()->is_immutable() ? texture->sampler() : nullptr;
  cmd_buf->SetShaderProgram(program, sampler);

  // Bind texture to use in the fragment shader.
  cmd_buf->BindTexture(/*set*/ 0, /*binding*/ 0, texture);

  // Struct to store all the push constant data in the vertex shader
  // so we only need to make a single call to PushConstants().
  struct VertexShaderPushConstants {
    alignas(16) vec3 origin;
    alignas(8) vec2 extent;
    alignas(8) std::array<vec2, 4> uvs;
  };

  // Set up the push constants struct with data from the renderable and z value.
  VertexShaderPushConstants constants = {
      .origin = vec3(rectangle.origin, z),
      .extent = rectangle.extent,
      .uvs = rectangle.clockwise_uvs,
  };

  // We offset by 16U to account for the fact that the previous call to
  // PushConstants() for the batch-level bounds was a glm::vec3, which
  // takes up 16 bytes with padding in the vertex shader.
  cmd_buf->PushConstants(constants, /*offset*/ 16U);

  // We make one more call to PushConstants() to push the color to the
  // fragment shader. This is so that the data aligns with the push constant
  // range for the fragment shader only, otherwise it would overlap the ranges
  // for both the vertex and fragment shaders.
  cmd_buf->PushConstants(color, /*offset*/ 80U);

  // In Vulkan, YUV textures don't have a color space defined by the format. The OETF (Opto
  // Electrical Transfer Function) for BT.709 is closely approximated by using power of 2 for the
  // RGB components of the sampled texture in the fragment shader. We make another call to
  // PushConstants() to push this gamma power value.
  cmd_buf->PushConstants(texture->is_yuv_format() ? 2.f : 1.f, /*offset*/ 96U);

  // Draw two triangles. The vertex shader knows how to use the gl_VertexIndex
  // of each vertex to compute the appropriate position and UV values.
  cmd_buf->Draw(/*vertex_count*/ 6);
}

bool IntersectsRenderArea(const Rectangle2D& rect, const std::optional<vk::Rect2D>& render_area) {
  if (!render_area.has_value()) {
    return true;
  }
  const float area_x0 = static_cast<float>(render_area->offset.x);
  const float area_y0 = static_cast<float>(render_area->offset.y);
  const float area_x1 = area_x0 + static_cast<float>(render_area->extent.width);
  const float area_y1 = area_y0 + static_cast<float>(render_area->extent.height);
  return rect.origin.x < area_x1 && (rect.origin.x + rect.extent.x) > area_x0 &&
         rect.origin.y < area_y1 && (rect.origin.y + rect.extent.y) > area_y0;
}

// Renders the batch of provided rectangles using the provided shader program.
// Renderables are separated into opaque and translucent groups. The opaque
// renderables are rendered from front-to-back while the translucent renderables
// are rendered from back-to-front.
void TraverseBatch(CommandBuffer* cmd_buf, vec3 bounds, ShaderProgramPtr program,
                   std::span<const Rectangle2D> rectangles, std::span<const TexturePtr> textures,
                   std::span<const RectangleCompositor::ColorData> color_data,
                   std::optional<vk::Rect2D> render_area = std::nullopt) {
  TRACE_DURATION("gfx", "RectangleCompositor::TraverseBatch");
  int64_t num_renderables = static_cast<int64_t>(rectangles.size());

  // Push the bounds as a constant for all renderables to be used in the vertex shader.
  cmd_buf->PushConstants(bounds);

  // Opaque, front to back.
  {
    cmd_buf->SetToDefaultState(CommandBuffer::DefaultState::kOpaque);
    cmd_buf->SetDepthTestAndWrite(true, true);

    float z = 1.f;
    for (int64_t i = num_renderables - 1; i >= 0; i--) {
      if (color_data[i].opacity == RectangleCompositor::Opacity::Opaque &&
          IntersectsRenderArea(rectangles[i], render_area)) {
        DrawSingle(cmd_buf, program, rectangles[i], textures[i].get(), color_data[i].color, z);
      }
      z += 1.f;
    }
  }

  // Translucent, back to front.
  {
    cmd_buf->SetToDefaultState(CommandBuffer::DefaultState::kPremultipliedAlpha);
    cmd_buf->SetDepthTestAndWrite(true, false);
    float z = static_cast<float>(rectangles.size());
    for (int64_t i = 0; i < num_renderables; i++) {
      if (color_data[i].opacity == RectangleCompositor::Opacity::Opaque ||
          !IntersectsRenderArea(rectangles[i], render_area)) {
        z -= 1.f;
        continue;
      }
      switch (color_data[i].opacity) {
        case RectangleCompositor::Opacity::Translucent:
          cmd_buf->SetBlendFactors(/*src_blend=*/vk::BlendFactor::eOne,
                                   /*dst_blend=*/vk::BlendFactor::eOneMinusSrcAlpha);
          break;
        case RectangleCompositor::Opacity::NonPremultipliedTranslucent:
          cmd_buf->SetBlendFactors(/*src_color_blend=*/vk::BlendFactor::eSrcAlpha,
                                   /*src_alpha_blend=*/vk::BlendFactor::eOne,
                                   /*dst_color_blend=*/vk::BlendFactor::eOneMinusSrcAlpha,
                                   /*dst_alpha_blend=*/vk::BlendFactor::eOneMinusSrcAlpha);
          break;
        case RectangleCompositor::Opacity::Opaque:
          FX_NOTREACHED();
          break;
      }
      DrawSingle(cmd_buf, program, rectangles[i], textures[i].get(), color_data[i].color, z);
      z -= 1.f;
    }
  }
}

void ApplyColorConversion(CommandBuffer* cmd_buf, ShaderProgramPtr program,
                          ImageViewPtr input_attachment,
                          const ColorConversionParams& color_conversion_params) {
  TRACE_DURATION("gfx", "RectangleCompositor::ApplyColorConversion");
  cmd_buf->SetToDefaultState(CommandBuffer::DefaultState::kOpaque);
  cmd_buf->SetDepthTestAndWrite(false, false);

  cmd_buf->SetShaderProgram(program, nullptr);

  cmd_buf->BindInputAttachment(/*set*/ 0, /*binding*/ 0, input_attachment);

  cmd_buf->PushConstants(color_conversion_params);

  // Draw one triangle. The vertex shader knows how to use the gl_VertexIndex
  // of each vertex to compute the appropriate position.
  cmd_buf->Draw(/*vertex_count*/ 3);
}

}  // anonymous namespace

// RectangleCompositor constructor. Initializes the shader program and allocates
// GPU buffers to store mesh data.
RectangleCompositor::RectangleCompositor(EscherWeakPtr escher)
    : escher_(escher),
      standard_program_(escher->shader_program_factory()->GetProgram(kFlatlandStandardProgram)),
      color_conversion_program_(
          escher->shader_program_factory()->GetProgram(kFlatlandColorConversionProgram)) {}

impl::FramebufferPtr RectangleCompositor::CreateFramebuffer(ImageViewPtr output_image_view,
                                                            TexturePtr depth_texture) {
  TRACE_DURATION("gfx", "RectangleCompositor::CreateFramebuffer");
  FX_DCHECK(output_image_view && depth_texture);
  RenderPassInfo render_pass_info;
  vk::Rect2D render_area = {{0, 0}, {output_image_view->width(), output_image_view->height()}};

  if (!RenderPassInfo::InitRenderPassInfo(&render_pass_info, render_area,
                                          std::move(output_image_view), std::move(depth_texture))) {
    FX_LOGS(ERROR) << "RectangleCompositor::CreateFramebuffer(): InitRenderPassInfo failed.";
    return nullptr;
  }

  auto& render_pass = escher_->render_pass_cache()->ObtainRenderPass(
      render_pass_info, /*allow_render_pass_creation=*/true);
  if (!render_pass) {
    FX_LOGS(ERROR) << "RectangleCompositor::CreateFramebuffer(): ObtainRenderPass failed.";
    return nullptr;
  }

  return fxl::MakeRefCounted<impl::Framebuffer>(escher_->resource_recycler(), render_pass,
                                                render_pass_info);
}

impl::FramebufferPtr RectangleCompositor::CreateColorConversionFramebuffer(
    ImageViewPtr output_image_view, TexturePtr depth_texture, ImagePtr transient_image) {
  TRACE_DURATION("gfx", "RectangleCompositor::CreateColorConversionFramebuffer");
  FX_DCHECK(output_image_view && depth_texture);
  RenderPassInfo render_pass_info;
  vk::Rect2D render_area = {{0, 0}, {output_image_view->width(), output_image_view->height()}};

  if (!transient_image) {
    transient_image = CreateTransientImage(output_image_view->image());
    if (!transient_image) {
      FX_LOGS(ERROR) << "RectangleCompositor::CreateColorConversionFramebuffer(): "
                        "CreateTransientImage failed.";
      return nullptr;
    }
  }

  auto transient_image_view = ImageView::New(std::move(transient_image));
  if (!SetupColorConversionDualPass(&render_pass_info, render_area, std::move(transient_image_view),
                                    std::move(output_image_view), std::move(depth_texture))) {
    FX_LOGS(ERROR) << "RectangleCompositor::CreateColorConversionFramebuffer(): "
                      "SetupColorConversionDualPass failed.";
    return nullptr;
  }

  auto& render_pass = escher_->render_pass_cache()->ObtainRenderPass(
      render_pass_info, /*allow_render_pass_creation=*/true);
  if (!render_pass) {
    FX_LOGS(ERROR) << "RectangleCompositor::CreateColorConversionFramebuffer(): "
                      "ObtainRenderPass failed.";
    return nullptr;
  }

  return fxl::MakeRefCounted<impl::Framebuffer>(escher_->resource_recycler(), render_pass,
                                                render_pass_info);
}

ImagePtr RectangleCompositor::GetTransientImage(
    const impl::FramebufferPtr& color_conversion_framebuffer) {
  if (!color_conversion_framebuffer) {
    return nullptr;
  }
  const auto& view = color_conversion_framebuffer->GetAttachment(kTransientTargetAttachmentIndex);
  return view ? view->image() : nullptr;
}

bool RectangleCompositor::CanShareTransientImage(const ImagePtr& transient_image,
                                                 const ImagePtr& target_image) {
  if (!transient_image || !target_image) {
    return false;
  }
  const auto& t_info = transient_image->info();
  const auto& target_info = target_image->info();
  return t_info.width == target_info.width && t_info.height == target_info.height &&
         t_info.format == target_info.format && t_info.color_space == target_info.color_space &&
         transient_image->use_protected_memory() == target_image->use_protected_memory();
}

void RectangleCompositor::DrawBatch(CommandBuffer* cmd_buf, std::span<const Rectangle2D> rectangles,
                                    std::span<const TexturePtr> textures,
                                    std::span<const ColorData> color_data,
                                    const impl::FramebufferPtr& framebuffer,
                                    std::span<const vk::Rect2D> render_areas) {
  TRACE_DURATION("gfx", "RectangleCompositor::DrawBatch");
  FX_CHECK(cmd_buf && framebuffer);
  FX_CHECK(rectangles.size() == textures.size());
  FX_CHECK(rectangles.size() == color_data.size());

  const auto& render_pass_info = framebuffer->render_pass_info();
  vec3 bounds(static_cast<float>(framebuffer->width() * 0.5),
              static_cast<float>(framebuffer->height() * 0.5), rectangles.size());

  // Color conversion is applied iff the framebuffer was created for the dual-pass color-conversion
  // render pass; see SetupColorConversionDualPass().  The standard render pass explicitly specifies
  // no subpasses, allowing a single default subpass to be created for it.
  const size_t num_subpasses = render_pass_info.subpasses.size();
  FX_DCHECK(num_subpasses == 0 || num_subpasses == 2);
  const bool apply_color_conversion = (num_subpasses == 2);

  auto draw_pass = [&](std::optional<vk::Rect2D> render_area) {
    // When color conversion is active, each render pass's synchronization for the transient image
    // (`kTransientTargetAttachmentIndex`) lives in the render pass rather than in a barrier here.
    // The image is cleared from `eUndefined`, so the render pass's `VK_SUBPASS_EXTERNAL`
    // dependency orders each render pass's layout transition and clear after earlier color writes,
    // and after an earlier render pass's subpass 1 input-attachment reads of a shared transient
    // image (both across consecutive `render_areas` passes within one `DrawBatch()` call and across
    // back-to-back `DrawBatch()` calls). Today the image is a regular image rather than a Vulkan
    // transient attachment (https://fxbug.dev/42176127), so `FillColorAttachmentDescription()`
    // requests that dependency in its non-loaded `kOptimalColorLayoutOp` branch; its `is_transient`
    // branch requests the same dependency.
    if (render_area.has_value()) {
      cmd_buf->BeginRenderPass(framebuffer, *render_area);
    } else {
      cmd_buf->BeginRenderPass(framebuffer);
    }
    TraverseBatch(cmd_buf, bounds, standard_program_, rectangles, textures, color_data,
                  render_area);

    if (apply_color_conversion) {
      cmd_buf->NextSubpass();
      ApplyColorConversion(cmd_buf, color_conversion_program_,
                           render_pass_info.color_attachments[kTransientTargetAttachmentIndex],
                           color_conversion_params_);
    }

    cmd_buf->EndRenderPass();
  };

  if (render_areas.empty()) {
    draw_pass(std::nullopt);
    return;
  }

  const vk::Rect2D fb_bounds({0, 0}, framebuffer->extent());
  for (const vk::Rect2D& area : render_areas) {
    vk::Rect2D clipped_area = area;
    impl::ClipToRect(&clipped_area, fb_bounds);
    if (clipped_area.extent.width == 0 || clipped_area.extent.height == 0) {
      continue;
    }
    draw_pass(clipped_area);
  }
}

void RectangleCompositor::SetColorConversionParams(
    const ColorConversionParams& color_conversion_params) {
  FX_LOGS(DEBUG) << "Color conversion params applied.";
  color_conversion_params_ = color_conversion_params;
}

// TODO(https://fxbug.dev/42176127): It doesn't seem like all platforms actually support transient
// images. So this is going to be a regular image for now.
ImagePtr RectangleCompositor::CreateTransientImage(const ImagePtr& image) {
  TRACE_DURATION("gfx", "RectangleCompositor::CreateTransientImage");
  ImageInfo info;
  info.format = image->info().format;
  info.width = image->info().width;
  info.height = image->info().height;
  info.sample_count = 1;
  info.usage = vk::ImageUsageFlagBits::eInputAttachment | vk::ImageUsageFlagBits::eColorAttachment;
  info.color_space = image->info().color_space;
  info.memory_flags = vk::MemoryPropertyFlagBits::eDeviceLocal;
  if (image->use_protected_memory()) {
    info.memory_flags |= vk::MemoryPropertyFlagBits::eProtected;
  }

  vk::Image vk_image =
      image_utils::CreateVkImage(escher_->vk_device(), info, vk::ImageLayout::eUndefined);
  if (!vk_image) {
    FX_LOGS(ERROR) << "RectangleCompositor::CreateTransientImage(): CreateVkImage failed.";
    return nullptr;
  }

  auto allocator = escher_->gpu_allocator();
  auto mem_requirements = escher_->vk_device().getImageMemoryRequirements(vk_image);
  auto memory = allocator->AllocateMemory(mem_requirements, info.memory_flags);
  if (!memory) {
    FX_LOGS(ERROR) << "RectangleCompositor::CreateTransientImage(): AllocateMemory failed.";
    escher_->vk_device().destroyImage(vk_image);
    return nullptr;
  }

  return impl::NaiveImage::AdoptVkImage(escher_->resource_recycler(), info, vk_image, memory,
                                        vk::ImageLayout::eUndefined);
}

// https://developer.arm.com/documentation/101897/0300/Buffers-and-textures/AFBC-textures-for-Vulkan
// In order to maintain ARM Framebuffer Compression (AFBC):
// - VkSampleCountFlagBits must be VK_SAMPLE_COUNT_1_BIT.
// - VkImageType must be VK_IMAGE_TYPE_2D.
// - VkImageTiling must be VK_IMAGE_TILING_OPTIMAL.
//
// VkImageUsageFlags must not contain:
// - VK_IMAGE_USAGE_STORAGE_BIT
// - VK_IMAGE_USAGE_TRANSIENT_ATTACHMENT_BIT
vk::ImageCreateInfo RectangleCompositor::GetDefaultImageConstraints(const vk::Format& vk_format,
                                                                    vk::ImageUsageFlags usage) {
  vk::ImageCreateInfo create_info;
  create_info.extent = vk::Extent3D{1, 1, 1};
  create_info.flags = {};
  create_info.format = vk_format;
  create_info.mipLevels = 1;
  create_info.arrayLayers = 1;

  create_info.samples = vk::SampleCountFlagBits::e1;
  create_info.imageType = vk::ImageType::e2D;
  create_info.tiling = vk::ImageTiling::eOptimal;

  // These constraints may be valid for non-AFBC use cases, so exclude these checks if needed.
  FX_DCHECK(!(usage & vk::ImageUsageFlagBits::eStorage));
  FX_DCHECK(!(usage & vk::ImageUsageFlagBits::eTransientAttachment));
  create_info.usage = usage;

  create_info.sharingMode = vk::SharingMode::eExclusive;
  create_info.initialLayout = vk::ImageLayout::eUndefined;
  return create_info;
}

static impl::RenderPassPtr WarmColorConversionDualPass(
    Escher* escher, vk::Format output_format, vk::ImageLayout output_swapchain_layout,
    vk::Format depth_format, const std::vector<SamplerPtr>& immutable_samplers,
    bool use_protected_memory) {
  RenderPassInfo::AttachmentInfo output_info{
      .format = output_format,
      .swapchain_layout = output_swapchain_layout,
      .sample_count = 1,
      .is_transient = false,
  };
  // TODO(https://fxbug.dev/42176127): Transient images are not supported on all GPUs, so this is
  // going to be a regular image for now.
  RenderPassInfo::AttachmentInfo transient_info{
      .format = output_format,
      .swapchain_layout = vk::ImageLayout::eUndefined,
      .sample_count = 1,
      .is_transient = false,

  };
  RenderPassInfo::AttachmentInfo depth_stencil_info{
      .format = depth_format,
      .sample_count = 1,
      .is_transient = false,
  };
  RenderPassInfo render_pass_info;
  InitRenderPassInfoHelper(&render_pass_info, transient_info, output_info, depth_stencil_info);

  return escher->render_pass_cache()->ObtainRenderPass(render_pass_info,
                                                       /*allow_render_pass_creation*/ true);
}

static impl::RenderPassPtr WarmSingleSubpass(Escher* escher, vk::Format output_format,
                                             vk::ImageLayout output_swapchain_layout,
                                             vk::Format depth_format,
                                             const std::vector<SamplerPtr>& immutable_samplers,
                                             bool use_protected_memory) {
  RenderPassInfo::AttachmentInfo output_info{
      .format = output_format,
      .swapchain_layout = output_swapchain_layout,
      .sample_count = 1,
      .is_transient = false,
  };
  RenderPassInfo::AttachmentInfo depth_stencil_info{
      .format = depth_format,
      .sample_count = 1,
      .is_transient = false,
  };
  RenderPassInfo render_pass_info;
  RenderPassInfo::InitRenderPassInfo(
      &render_pass_info, output_info, depth_format, vk::Format::eUndefined, /*sample_count=*/1,
      // TODO(https://fxbug.dev/42176127): Transient images are not supported on
      // all GPUs, so this is going to be a regular image for now.
      /*use_transient_depth_and_msaa=*/false);

  return escher->render_pass_cache()->ObtainRenderPass(render_pass_info,
                                                       /*allow_render_pass_creation*/ true);
}

// Generate pipelines for the specified shader program.  Variants pipelines are generated for each
// "immutable sampler"; these are used for displaying various types of YUV video.  Static state for
// the pipeline (e.g. stencil buffer state, etc.) is provided by |cbps|.
static void WarmProgramHelper(impl::PipelineLayoutCache* pipeline_layout_cache,
                              const ShaderProgramPtr& program, CommandBufferPipelineState* cbps,
                              const std::vector<SamplerPtr>& immutable_samplers) {
  TRACE_DURATION("gfx", "RectangleCompositor::WarmProgramHelper");

  // Generate pipeline which doesn't require an immutable sampler.
  PipelineLayoutPtr layout = program->ObtainPipelineLayout(pipeline_layout_cache, nullptr);
  cbps->FlushGraphicsPipeline(layout.get(), program.get());

  // Generate pipelines which require immutable samplers.
  for (auto& sampler : immutable_samplers) {
    PipelineLayoutPtr layout = program->ObtainPipelineLayout(pipeline_layout_cache, sampler);
    cbps->FlushGraphicsPipeline(layout.get(), program.get());
  }
}

void RectangleCompositor::WarmPipelineCache(vk::Format output_format,
                                            vk::ImageLayout output_swapchain_layout,
                                            vk::Format depth_format,
                                            const std::vector<SamplerPtr>& immutable_samplers,
                                            bool use_protected_memory) {
  TRACE_DURATION("gfx", "RectangleCompositor::WarmPipelineCache");
  auto escher = escher_.get();

  // Check if a standard render pass (i.e. no color correction, etc.) is already cached, or a new
  // one needs to be generated/cached.  Then check if the necessary pipelines are already cached, or
  // if new ones need to be generated/cached.
  {
    auto standard_render_pass =
        WarmSingleSubpass(escher, output_format, output_swapchain_layout, depth_format,
                          immutable_samplers, use_protected_memory);
    CommandBufferPipelineState cbps(escher_.get()->pipeline_builder()->GetWeakPtr());
    cbps.set_render_pass(standard_render_pass.get());

    cbps.SetToDefaultState(CommandBuffer::DefaultState::kOpaque);
    cbps.SetDepthTestAndWrite(true, true);
    WarmProgramHelper(escher->pipeline_layout_cache(), standard_program_, &cbps,
                      immutable_samplers);

    cbps.SetToDefaultState(CommandBuffer::DefaultState::kPremultipliedAlpha);
    cbps.SetDepthTestAndWrite(true, false);
    WarmProgramHelper(escher->pipeline_layout_cache(), standard_program_, &cbps,
                      immutable_samplers);

    cbps.SetToDefaultState(CommandBuffer::DefaultState::kStraightAlpha);
    cbps.SetDepthTestAndWrite(true, false);
    WarmProgramHelper(escher->pipeline_layout_cache(), standard_program_, &cbps,
                      immutable_samplers);
  }

  // Check if a "color correction" render pass is already cached, or a new one needs to be
  // generated/cached.  Then check if the necessary pipelines are already cached, or if new ones
  // need to be generated/cached.
  //
  // The "color correction" render pass consists of two subpasses:
  // - standard pass for opaque and translucent client images
  // - color correction subpass to adjust the pixels rendered by the first subpass.
  {
    auto color_conversion_render_pass =
        WarmColorConversionDualPass(escher_.get(), output_format, output_swapchain_layout,
                                    depth_format, immutable_samplers, use_protected_memory);

    CommandBufferPipelineState cbps(escher_.get()->pipeline_builder()->GetWeakPtr());
    cbps.set_render_pass(color_conversion_render_pass.get());

    // Draw opaque rects.
    cbps.SetToDefaultState(CommandBuffer::DefaultState::kOpaque);
    cbps.SetDepthTestAndWrite(true, true);
    WarmProgramHelper(escher->pipeline_layout_cache(), standard_program_, &cbps,
                      immutable_samplers);

    // Draw transluscent rects.
    cbps.SetToDefaultState(CommandBuffer::DefaultState::kPremultipliedAlpha);
    cbps.SetDepthTestAndWrite(true, false);
    WarmProgramHelper(escher->pipeline_layout_cache(), standard_program_, &cbps,
                      immutable_samplers);

    cbps.SetToDefaultState(CommandBuffer::DefaultState::kStraightAlpha);
    cbps.SetDepthTestAndWrite(true, false);
    WarmProgramHelper(escher->pipeline_layout_cache(), standard_program_, &cbps,
                      immutable_samplers);

    // Do full-screen color conversion.
    cbps.IncrementSubpass();
    cbps.SetToDefaultState(CommandBuffer::DefaultState::kOpaque);
    cbps.SetDepthTestAndWrite(false, false);
    WarmProgramHelper(escher->pipeline_layout_cache(), color_conversion_program_, &cbps, {});
  }
}

}  // namespace escher
