// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/flatland/renderer/vk_renderer.h"

#include <fidl/fuchsia.sysmem2/cpp/fidl.h>
#include <lib/async/cpp/wait.h>
#include <lib/async/default.h>
#include <lib/fidl/cpp/wire_natural_conversions.h>
#include <lib/fit/defer.h>
#include <zircon/assert.h>
#include <zircon/errors.h>
#include <zircon/status.h>
#include <zircon/types.h>

#include <algorithm>
#include <array>
#include <limits>
#include <span>

#include "src/lib/fidl/contrib/fpromise/client.h"
#include "src/ui/lib/escher/escher.h"
#include "src/ui/lib/escher/flatland/rectangle_compositor.h"
#include "src/ui/lib/escher/forward_declarations.h"
#include "src/ui/lib/escher/impl/naive_image.h"
#include "src/ui/lib/escher/impl/semaphore_pool.h"
#include "src/ui/lib/escher/impl/vulkan_utils.h"
#include "src/ui/lib/escher/renderer/batch_gpu_uploader.h"
#include "src/ui/lib/escher/renderer/render_funcs.h"
#include "src/ui/lib/escher/renderer/sampler_cache.h"
#include "src/ui/lib/escher/third_party/granite/vk/command_buffer.h"
#include "src/ui/lib/escher/util/fuchsia_utils.h"
#include "src/ui/lib/escher/util/image_utils.h"
#include "src/ui/lib/escher/vk/impl/framebuffer.h"
#include "src/ui/scenic/lib/flatland/buffers/util.h"
#include "src/ui/scenic/lib/flatland/image_formats.h"
#include "src/ui/scenic/lib/utils/pmr_stack_arena.h"
#include "src/ui/scenic/lib/utils/shader_warmup.h"

#include <glm/glm.hpp>
#include <glm/gtc/type_ptr.hpp>
#include <vulkan/vulkan.hpp>

namespace flatland {
namespace {

using allocation::BufferCollectionUsage;

// TODO(https://fxbug.dev/42072347): We support two framebuffer formats and warmup for both.
// * RGBA is the only supported format for AFBC on mali. Should be the default in production.
// * BGRA is the only format that allows screen capture and testing on mali. It is also used as
// default on screenshots.
constexpr std::array<VulkanSysmemFormat, 2> kSupportedRenderTargetImageFormats = {{
    {.vk_format = vk::Format::eR8G8B8A8Srgb},
    {.vk_format = vk::Format::eB8G8R8A8Srgb},
}};

constexpr std::array<VulkanSysmemFormat, 2> kSupportedReadbackImageFormats = {{
    {.vk_format = vk::Format::eR8G8B8A8Srgb},
    {.vk_format = vk::Format::eB8G8R8A8Srgb},
}};

std::span<const VulkanSysmemFormat> GetSupportedImageFormatsForBufferCollectionUsage(
    BufferCollectionUsage usage) {
  switch (usage) {
    case BufferCollectionUsage::kClientImage:
      return SupportedClientImageFormats();
    case BufferCollectionUsage::kRenderTarget:
      return kSupportedRenderTargetImageFormats;
    case BufferCollectionUsage::kReadback:
      return kSupportedReadbackImageFormats;
  }
}

const vk::Filter kDefaultFilter = vk::Filter::eLinear;

// Black color to replace protected content when we aren't in protected mode, i.e. Screenshots.
const glm::vec4 kProtectedReplacementColorInRGBA = glm::vec4(0, 0, 0, 1);

// Returns the corresponding Vulkan image format to use given the provided
// Zircon image format.
vk::Format ConvertToVkFormat(const fuchsia_images2::PixelFormat pixel_format) {
  switch (pixel_format) {
    // These two Zircon formats correspond to the Sysmem BGRA32 format.
    case fuchsia_images2::PixelFormat::kB8G8R8A8:
      return vk::Format::eB8G8R8A8Srgb;
    // These two Zircon formats correspond to the Sysmem R8G8B8A8 format.
    case fuchsia_images2::PixelFormat::kR8G8B8A8:
      return vk::Format::eR8G8B8A8Srgb;
    case fuchsia_images2::PixelFormat::kNv12:
      return vk::Format::eG8B8R82Plane420Unorm;
    case fuchsia_images2::PixelFormat::kR5G6B5:
      return vk::Format::eR5G6B5UnormPack16;
    default:
      FX_CHECK(false) << "Unsupported Zircon pixel format: " << static_cast<uint32_t>(pixel_format);
      return vk::Format::eUndefined;
  }
}

// Create a default 1x1 texture for solid color renderables which are not associated
// with an image.
escher::TexturePtr CreateWhiteTexture(escher::Escher* escher,
                                      escher::BatchGpuUploader* gpu_uploader) {
  FX_DCHECK(escher);
  uint8_t channels[4];
  channels[0] = channels[1] = channels[2] = channels[3] = 255;
  auto image = escher->NewRgbaImage(gpu_uploader, 1, 1, channels);
  return escher->NewTexture(std::move(image), vk::Filter::eNearest);
}

escher::TexturePtr CreateDepthTexture(escher::Escher* escher,
                                      const escher::ImagePtr& output_image) {
  escher::TexturePtr depth_buffer;
  escher::RenderFuncs::ObtainDepthTexture(
      escher, output_image->use_protected_memory(), output_image->info(),
      escher->device()->caps().GetMatchingDepthStencilFormat().value, depth_buffer);
  return depth_buffer;
}

std::atomic<uint64_t> next_buffer_collection_id = 1;

uint64_t GetNextBufferCollectionId() { return next_buffer_collection_id++; }

std::string GetNextBufferCollectionIdString(const std::string& prefix) {
  // Would use std::ostringstream here, except it bloats binary size by ~50kB, causing CQ to fail.
  return prefix + "-" + std::to_string(GetNextBufferCollectionId());
}

std::string GetImageName(const BufferCollectionUsage usage) {
  switch (usage) {
    case BufferCollectionUsage::kRenderTarget:
      return "FlatlandRenderTargetMemory";
    case BufferCollectionUsage::kReadback:
      return "FlatlandReadbackMemory";
    default:
      FX_NOTREACHED();
      return "";
  }
}

vk::ImageUsageFlags GetImageUsageFlags(const BufferCollectionUsage usage) {
  switch (usage) {
    case BufferCollectionUsage::kRenderTarget:
      return escher::RectangleCompositor::kRenderTargetUsageFlags |
             vk::ImageUsageFlagBits::eTransferSrc;
    case BufferCollectionUsage::kReadback:
      return vk::ImageUsageFlagBits::eTransferDst;
    // Reached via `CreateGpuCollection()` -> `SetConstraintsAndCreateVulkanBufferCollection()`.
    case BufferCollectionUsage::kClientImage:
      return escher::RectangleCompositor::kTextureUsageFlags;
    default:
      FX_NOTREACHED();
      return static_cast<vk::ImageUsageFlags>(0);
  }
}

fidl::WireSyncClient<fuchsia_sysmem2::BufferCollection>
CreateBufferCollectionPtrWithEmptyConstraints(
    fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
    fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token) {
  auto endpoints = fidl::CreateEndpoints<fuchsia_sysmem2::BufferCollection>();
  if (endpoints.is_error()) {
    FX_LOGS(ERROR) << "Could not create end-points: " << endpoints.status_string();
    return {};
  }

  fidl::Arena arena;
  fidl::OneWayStatus result = sysmem_allocator->BindSharedCollection(
      fuchsia_sysmem2::wire::AllocatorBindSharedCollectionRequest::Builder(arena)
          .token(std::move(token))
          .buffer_collection_request(std::move(endpoints->server))
          .Build());
  if (!result.ok()) {
    FX_LOGS(ERROR) << "Could not bind buffer collection: " << result.status_string();
    return {};
  }

  fidl::WireSyncClient<fuchsia_sysmem2::BufferCollection> buffer_collection{
      std::move(endpoints->client)};
  // Intentionally do not set the constraints field of the request.
  result = buffer_collection->SetConstraints({});
  if (!result.ok()) {
    FX_LOGS(ERROR) << "Cannot set constraints: " << result.status_string();
    return {};
  }

  return buffer_collection;
}

std::vector<vk::ImageFormatConstraintsInfoFUCHSIA> GetVulkanImageFormatConstraints(
    const BufferCollectionUsage usage, const std::optional<fuchsia_math::SizeU> size) {
  const auto supported_formats = GetSupportedImageFormatsForBufferCollectionUsage(usage);
  std::vector<vk::ImageFormatConstraintsInfoFUCHSIA> constraint_infos;
  constraint_infos.reserve(supported_formats.size());
  for (const auto& format : supported_formats) {
    vk::ImageCreateInfo create_info = escher::RectangleCompositor::GetDefaultImageConstraints(
        format.vk_format, GetImageUsageFlags(usage));
    if (size.has_value() && size.value().width() && size.value().height()) {
      create_info.extent = vk::Extent3D{size.value().width(), size.value().height(), 1};
    }

    vk::ImageFormatConstraintsInfoFUCHSIA format_info =
        escher::GetDefaultImageFormatConstraintsInfo(create_info);
    if (format.sysmem_pixel_format != fuchsia_images2::PixelFormat::kInvalid) {
      format_info.setSysmemPixelFormat(fidl::ToUnderlying(format.sysmem_pixel_format));
    }
    constraint_infos.push_back(format_info);
  }

  return constraint_infos;
}

bool IsValidImage(const allocation::ImageMetadata& metadata) {
  // The metadata can't have an invalid collection id.
  if (metadata.collection_id == allocation::kInvalidId) {
    FX_LOGS(WARNING) << "Image has invalid collection id.";
    return false;
  }

  // The metadata can't have an invalid identifier.
  if (metadata.identifier == allocation::kInvalidImageId) {
    FX_LOGS(WARNING) << "Image has invalid identifier.";
    return false;
  }

  // Check we have valid dimensions.
  if (metadata.width == 0 || metadata.height == 0) {
    FX_LOGS(WARNING) << "Image has invalid dimensions: "
                     << "(" << metadata.width << ", " << metadata.height << ").";
    return false;
  }

  return true;
}

}  // anonymous namespace

std::pmr::vector<vk::Rect2D> ComputeAlignedDamageRenderAreas(
    std::span<const types::Rectangle> damage_rects, vk::Extent2D fb_extent,
    vk::Extent2D granularity, std::pmr::memory_resource* resource) {
  FX_DCHECK(resource != nullptr);
  if (damage_rects.empty() || fb_extent.width == 0 || fb_extent.height == 0) {
    return std::pmr::vector<vk::Rect2D>(resource);
  }

  // Heuristics trading off per-pass setup overhead against tile-bandwidth savings: cap partial
  // rendering at 3 passes, fall back to a full-frame render above 70% framebuffer coverage, and
  // collapse very large input sets into a single bounding box to bound coalescing work.
  constexpr size_t kMaxPartialRenderAreas = 3;
  constexpr uint64_t kMaxPartialAreaNumerator = 7;
  constexpr uint64_t kMaxPartialAreaDenominator = 10;
  constexpr size_t kMaxCoalesceInputRects = 64;
  const uint32_t gw = std::max(1u, granularity.width);
  const uint32_t gh = std::max(1u, granularity.height);

  struct Bounds {
    uint32_t x0;
    uint32_t y0;
    uint32_t x1;
    uint32_t y1;

    uint64_t Area() const {
      return static_cast<uint64_t>(x1 - x0) * static_cast<uint64_t>(y1 - y0);
    }
    bool Overlaps(const Bounds& o) const {
      return x0 < o.x1 && o.x0 < x1 && y0 < o.y1 && o.y0 < y1;
    }
    bool OverlapsOrTouches(const Bounds& o) const {
      return x0 <= o.x1 && o.x0 <= x1 && y0 <= o.y1 && o.y0 <= y1;
    }
    Bounds Union(const Bounds& o) const {
      return {
          .x0 = std::min(x0, o.x0),
          .y0 = std::min(y0, o.y0),
          .x1 = std::max(x1, o.x1),
          .y1 = std::max(y1, o.y1),
      };
    }
  };

  std::pmr::vector<Bounds> rects(resource);
  rects.reserve(std::min(damage_rects.size(), kMaxCoalesceInputRects + 1));

  // Merge strictly overlapping pairs or touching pairs that share an exact full edge (zero waste),
  // leaving corner-touching and L-shaped pairs separate.
  auto should_merge_unconditionally = [](const Bounds& a, const Bounds& b) {
    return a.Overlaps(b) || (a.OverlapsOrTouches(b) && a.Union(b).Area() == a.Area() + b.Area());
  };

  auto absorb_into = [&rects, &should_merge_unconditionally](size_t idx) {
    bool merged = true;
    while (merged) {
      merged = false;
      for (size_t k = 0; k < rects.size(); ++k) {
        if (k == idx) {
          continue;
        }
        if (should_merge_unconditionally(rects[idx], rects[k])) {
          rects[idx] = rects[idx].Union(rects[k]);
          const size_t last = rects.size() - 1;
          if (k != last) {
            rects[k] = rects[last];
            if (idx == last) {
              idx = k;
            }
          }
          rects.pop_back();
          merged = true;
          break;
        }
      }
    }
  };

  bool overflowed = false;
  Bounds bounding_box{};
  for (const types::Rectangle& r : damage_rects) {
    if (r.width() <= 0 || r.height() <= 0) {
      continue;
    }
    const int64_t clamped_x0 = std::clamp<int64_t>(r.x(), 0, static_cast<int64_t>(fb_extent.width));
    const int64_t clamped_y0 =
        std::clamp<int64_t>(r.y(), 0, static_cast<int64_t>(fb_extent.height));
    const int64_t clamped_x1 = std::clamp<int64_t>(static_cast<int64_t>(r.x()) + r.width(), 0,
                                                   static_cast<int64_t>(fb_extent.width));
    const int64_t clamped_y1 = std::clamp<int64_t>(static_cast<int64_t>(r.y()) + r.height(), 0,
                                                   static_cast<int64_t>(fb_extent.height));
    if (clamped_x1 <= clamped_x0 || clamped_y1 <= clamped_y0) {
      continue;
    }

    const uint32_t aligned_x0 = (static_cast<uint32_t>(clamped_x0) / gw) * gw;
    const uint32_t aligned_y0 = (static_cast<uint32_t>(clamped_y0) / gh) * gh;
    const uint64_t ceil_x1 = ((static_cast<uint64_t>(clamped_x1) + gw - 1) / gw) * gw;
    const uint64_t ceil_y1 = ((static_cast<uint64_t>(clamped_y1) + gh - 1) / gh) * gh;
    const uint32_t aligned_x1 = static_cast<uint32_t>(std::min<uint64_t>(ceil_x1, fb_extent.width));
    const uint32_t aligned_y1 =
        static_cast<uint32_t>(std::min<uint64_t>(ceil_y1, fb_extent.height));
    const Bounds aligned{.x0 = aligned_x0, .y0 = aligned_y0, .x1 = aligned_x1, .y1 = aligned_y1};

    if (overflowed) {
      bounding_box = bounding_box.Union(aligned);
      continue;
    }

    rects.push_back(aligned);
    absorb_into(rects.size() - 1);
    if (rects.size() > kMaxCoalesceInputRects) {
      bounding_box = rects[0];
      for (size_t i = 1; i < rects.size(); ++i) {
        bounding_box = bounding_box.Union(rects[i]);
      }
      rects.clear();
      overflowed = true;
    }
  }

  if (overflowed) {
    rects.assign(1, bounding_box);
  }

  // Returning empty when all rectangles clamp to empty intentionally signals a full-frame
  // fallback; callers intending a no-op frame filter upstream or skip `Render()`.
  if (rects.empty()) {
    return std::pmr::vector<vk::Rect2D>(resource);
  }

  const uint64_t fb_area =
      static_cast<uint64_t>(fb_extent.width) * static_cast<uint64_t>(fb_extent.height);
  auto exceeds_area_limit = [&rects, fb_area] {
    uint64_t total_area = 0;
    for (const Bounds& b : rects) {
      total_area += b.Area();
    }
    return total_area * kMaxPartialAreaDenominator > fb_area * kMaxPartialAreaNumerator;
  };

  if (exceeds_area_limit()) {
    return std::pmr::vector<vk::Rect2D>(resource);
  }

  while (rects.size() > kMaxPartialRenderAreas) {
    size_t best_i = 0;
    size_t best_j = 1;
    uint64_t best_waste = std::numeric_limits<uint64_t>::max();
    for (size_t i = 0; i < rects.size(); ++i) {
      for (size_t j = i + 1; j < rects.size(); ++j) {
        const uint64_t merged_area = rects[i].Union(rects[j]).Area();
        const uint64_t separate_area = rects[i].Area() + rects[j].Area();
        const uint64_t waste = merged_area > separate_area ? merged_area - separate_area : 0;
        if (waste < best_waste) {
          best_waste = waste;
          best_i = i;
          best_j = j;
        }
      }
    }
    rects[best_i] = rects[best_i].Union(rects[best_j]);
    rects[best_j] = rects.back();
    rects.pop_back();
    absorb_into(best_i);
    if (exceeds_area_limit()) {
      return std::pmr::vector<vk::Rect2D>(resource);
    }
  }

  std::pmr::vector<vk::Rect2D> result(resource);
  result.reserve(rects.size());
  for (const Bounds& b : rects) {
    result.emplace_back(vk::Offset2D(static_cast<int32_t>(b.x0), static_cast<int32_t>(b.y0)),
                        vk::Extent2D(b.x1 - b.x0, b.y1 - b.y0));
  }
  return result;
}

// `VkRenderer`-private slot record whose fields `VkRenderer` manages directly.
struct VkRenderer::VkGpuCollection final : public Renderer::GpuCollection {
  VkGpuCollection(GlobalBufferCollectionId collection_id, vk::Device vk_device,
                  PFN_vkDestroyBufferCollectionFUCHSIA vk_destroy_buffer_collection,
                  const async_dispatcher_t* main_dispatcher,
                  vk::BufferCollectionFUCHSIA vk_collection)
      : collection_id(collection_id),
        vk_device(vk_device),
        vk_destroy_buffer_collection(vk_destroy_buffer_collection),
        main_dispatcher(main_dispatcher),
        vk_collection(vk_collection) {}

  ~VkGpuCollection() override {
    FX_DCHECK(main_dispatcher == async_get_default_dispatcher());
    TRACE_DURATION("gfx", "vkDestroyBufferCollectionFUCHSIA", "collection_id", collection_id);
    FX_DCHECK(vk_collection);
    FX_DCHECK(vk_destroy_buffer_collection != nullptr);
    vk_destroy_buffer_collection(static_cast<VkDevice>(vk_device),
                                 static_cast<VkBufferCollectionFUCHSIA>(vk_collection), nullptr);
  }

  const GlobalBufferCollectionId collection_id;
  const vk::Device vk_device;
  const PFN_vkDestroyBufferCollectionFUCHSIA vk_destroy_buffer_collection;
  const async_dispatcher_t* const main_dispatcher;
  const vk::BufferCollectionFUCHSIA vk_collection;

  // Uses a `std::mutex` rather than `std::once_flag` so main lends its deadline
  // via futex priority inheritance if it blocks behind a worker querying the
  // collection's first image (image_import/DESIGN.md#requirements).
  std::mutex properties_mutex;
  std::optional<vk::BufferCollectionPropertiesFUCHSIA> properties FXL_GUARDED_BY(properties_mutex);
};

// `VkRenderer`-private slot record whose fields `VkRenderer` manages directly.
struct VkRenderer::VkGpuImage final : public Renderer::GpuImage {
  VkGpuImage(vk::Device vk_device, GlobalImageId image_id,
             const async_dispatcher_t* main_dispatcher, vk::Image vk_image,
             escher::GpuMemPtr gpu_mem, escher::ImageInfo image_info,
             vk::ImageLayout initial_layout, bool is_protected,
             vk::ComponentMapping ycbcr_components)
      : initial_layout(initial_layout),
        image_info(image_info),
        is_protected(is_protected),
        vk_device(vk_device),
        image_id(image_id),
        main_dispatcher(main_dispatcher),
        vk_image(vk_image),
        gpu_mem(std::move(gpu_mem)),
        ycbcr_components(ycbcr_components) {}

  ~VkGpuImage() override {
    if (texture) {
      // `NaiveImage::AdoptBoundVkImage()` took ownership of `vk_image` and
      // `gpu_mem`; releasing `texture` hands destruction to Escher's `ResourceRecycler`,
      // which is main-thread only.
      FX_DCHECK(main_dispatcher == async_get_default_dispatcher());
      return;
    }
    // Never sampled, so no command buffer references `vk_image`, and Vulkan requires only
    // that no other thread uses it: safe on any thread (image_import/DESIGN.md#renderer-contract).
    TRACE_DURATION("gfx", "VkGpuImage::~VkGpuImage[unwrapped]", "image_id", image_id.value());
    FX_DCHECK(vk_image);
    {
      TRACE_DURATION("gfx", "vkDestroyImage", "image_id", image_id.value());
      vk_device.destroyImage(vk_image, nullptr);
      vk_image = nullptr;
    }
    gpu_mem = nullptr;
  }

  bool WasSampled() const override {
    FX_DCHECK(main_dispatcher == async_get_default_dispatcher());
    return static_cast<bool>(texture);
  }

  // Ordered to eliminate padding and keep per-frame render fields (`texture`, `is_protected`,
  // `layout_transitioned`) in the first cache line.
  escher::TexturePtr texture;
  const vk::ImageLayout initial_layout;
  const escher::ImageInfo image_info;
  const bool is_protected;
  bool layout_transitioned = false;
  const vk::Device vk_device;
  const GlobalImageId image_id;
  const async_dispatcher_t* const main_dispatcher;
  vk::Image vk_image;
  escher::GpuMemPtr gpu_mem;
  const vk::ComponentMapping ycbcr_components;
};

VkRenderer::VkRenderer(escher::EscherWeakPtr escher)
    : escher_(std::move(escher)),
      vk_device_(escher_->vk_device()),
      vk_main_queue_(escher_->device()->vk_main_queue()),
      vk_loader_(escher_->device()->dispatch_loader()),
      is_virtual_gpu_(escher_->device()->caps().is_virtual_gpu),
      vk_physical_device_memory_properties_([this] {
        TRACE_DURATION("gfx", "vkGetPhysicalDeviceMemoryProperties");
        return escher_->vk_physical_device().getMemoryProperties();
      }()),
      compositor_(escher::RectangleCompositor(escher_)),
      render_target_collections_(4, &pool_resource_),
      readback_collections_(4, &pool_resource_),
      render_target_map_(8, &pool_resource_),
      readback_image_map_(4, &pool_resource_),
      keep_release_semaphores_alive_(is_virtual_gpu_),
      main_dispatcher_(async_get_default_dispatcher()),
      pending_semaphore_waits_(&pool_resource_) {
  auto gpu_uploader = escher::BatchGpuUploader::New(escher_, /*frame_trace_number*/ 0);
  FX_DCHECK(gpu_uploader);

  white_texture_ = CreateWhiteTexture(escher_.get(), gpu_uploader.get());
  gpu_uploader->Submit();

  {
    TRACE_DURATION("gfx", "VkRenderer::Initialize");
    WaitIdle();
  }
}

VkRenderer::~VkRenderer() {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());

  // `WaitIdle()` must finish before canceling pending waits and returning their
  // `escher::SemaphorePtr` references to `SemaphorePool`; explicit `clear()` keeps that ordering
  // independent of member declaration order.
  if (!pending_semaphore_waits_.empty()) {
    WaitIdle();
    pending_semaphore_waits_.clear();
  }

  for (const auto* collections : {&render_target_collections_, &readback_collections_}) {
    for (const auto& [collection_id, collection] : *collections) {
      DestroyVulkanBufferCollection(collection_id, collection.vk_collection);
    }
  }
}

void VkRenderer::DestroyVulkanBufferCollection(GlobalBufferCollectionId collection_id,
                                               vk::BufferCollectionFUCHSIA vk_collection) const {
  TRACE_DURATION("gfx", "vkDestroyBufferCollectionFUCHSIA", "collection_id", collection_id);
  vk_device_.destroyBufferCollectionFUCHSIA(vk_collection, nullptr, vk_loader_);
}

fit::result<ImportImageError, std::unique_ptr<Renderer::GpuCollection>>
VkRenderer::CreateGpuCollection(GlobalBufferCollectionId collection_id,
                                fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token) {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());
  if (collection_id == allocation::kInvalidId || !token.is_valid()) {
    return fit::error(ImportImageError::kCollectionFailed);
  }

  // Opt in to any speculative constraints oplock attached to this token before transferring it to
  // Vulkan (sysmem validates size-independence before activating the oplock).
  // TODO(https://fxbug.dev/597767836): Skip opt-in on post-allocation late weak tokens if a hint
  // is plumbed from RegisterBufferCollection.
  oplock_participant_.OptIn(token.borrow(), collection_id);

  auto vk_collection = SetConstraintsAndCreateVulkanBufferCollection(
      collection_id, std::move(token), BufferCollectionUsage::kClientImage, std::nullopt);
  if (!vk_collection) {
    return fit::error(ImportImageError::kCollectionFailed);
  }
  return fit::ok(std::make_unique<VkGpuCollection>(collection_id, vk_device_,
                                                   vk_loader_.vkDestroyBufferCollectionFUCHSIA,
                                                   main_dispatcher_, *vk_collection));
}

fit::result<ImportImageError, std::unique_ptr<Renderer::GpuImage>> VkRenderer::CreateGpuImage(
    const ImageMetadata& metadata, GpuCollection& collection, uint64_t per_buffer_bytes) {
  TRACE_DURATION("gfx", "VkRenderer::CreateGpuImage", "image_id", metadata.identifier.value(),
                 "collection_id", metadata.collection_id);
  if (!IsValidImage(metadata)) {
    return fit::error(ImportImageError::kGpuImportFailed);
  }

  auto& vk_collection = static_cast<VkGpuCollection&>(collection);
  FX_CHECK(metadata.collection_id == vk_collection.collection_id);
  vk::BufferCollectionPropertiesFUCHSIA properties;
  {
    std::scoped_lock properties_lock(vk_collection.properties_mutex);
    if (!vk_collection.properties.has_value()) {
      vk::ResultValue<vk::BufferCollectionPropertiesFUCHSIA> properties_result(
          vk::Result::eErrorUnknown, vk::BufferCollectionPropertiesFUCHSIA{});
      {
        TRACE_DURATION("gfx", "vkGetBufferCollectionPropertiesFUCHSIA", "image_id",
                       metadata.identifier.value(), "collection_id", vk_collection.collection_id);
        properties_result = vk_device_.getBufferCollectionPropertiesFUCHSIA(
            vk_collection.vk_collection, vk_loader_);
      }
      if (properties_result.result != vk::Result::eSuccess) {
        FX_LOGS(WARNING) << "Could not get buffer collection properties: "
                         << vk::to_string(properties_result.result);
        return fit::error(ImportImageError::kGpuImportFailed);
      }
      vk_collection.properties = properties_result.value;
    }
    properties = *vk_collection.properties;
  }

  if (properties.bufferCount <= metadata.vmo_index) {
    FX_LOGS(ERROR) << "Specified vmo index is out of bounds: " << metadata.vmo_index;
    return fit::error(ImportImageError::kInvalidVmoIndex);
  }

  if (properties.memoryTypeBits == 0) {
    FX_LOGS(ERROR) << "Buffer collection reported zero Vulkan memoryTypeBits.";
    return fit::error(ImportImageError::kGpuImportFailed);
  }

  const bool is_protected =
      (vk_physical_device_memory_properties_
           .memoryTypes[escher::CountTrailingZeros(properties.memoryTypeBits)]
           .propertyFlags &
       vk::MemoryPropertyFlagBits::eProtected) == vk::MemoryPropertyFlagBits::eProtected;

  vk::BufferCollectionImageCreateInfoFUCHSIA collection_image_info;
  collection_image_info.collection = vk_collection.vk_collection;
  collection_image_info.index = metadata.vmo_index;

  // The same list of formats was provided when specifying constraints in
  // `CreateGpuCollection()`; `createInfoIndex` is the index into that list, in
  // the same order that it was provided.
  const auto supported_formats = SupportedClientImageFormats();
  if (properties.createInfoIndex >= supported_formats.size()) {
    FX_LOGS(ERROR) << "Buffer collection createInfoIndex out of bounds: "
                   << properties.createInfoIndex;
    return fit::error(ImportImageError::kGpuImportFailed);
  }
  const vk::Format pixel_format = supported_formats[properties.createInfoIndex].vk_format;
  vk::ImageCreateInfo create_info = escher::RectangleCompositor::GetDefaultImageConstraints(
      pixel_format, escher::RectangleCompositor::kTextureUsageFlags);
  create_info.extent = vk::Extent3D{metadata.width, metadata.height, 1};
  create_info.setPNext(&collection_image_info);
  if (is_protected) {
    create_info.flags |= vk::ImageCreateFlagBits::eProtected;
  }
  if (per_buffer_bytes == 0) {
    return fit::error(ImportImageError::kImageTooLarge);
  }

  vk::Image image;
  {
    vk::ResultValue<vk::Image> image_result(vk::Result::eErrorUnknown, vk::Image{});
    {
      TRACE_DURATION("gfx", "vkCreateImage", "image_id", metadata.identifier.value());
      image_result = vk_device_.createImage(create_info);
    }
    if (image_result.result != vk::Result::eSuccess) {
      FX_LOGS(ERROR) << "vkCreateImage failed: " << vk::to_string(image_result.result);
      return fit::error(ImportImageError::kGpuImportFailed);
    }
    image = image_result.value;
  }
  auto destroy_image_on_error = fit::defer([this, image, id = metadata.identifier.value()] {
    TRACE_DURATION("gfx", "vkDestroyImage", "image_id", id);
    vk_device_.destroyImage(image, nullptr);
  });

  vk::MemoryRequirements memory_requirements;
  {
    TRACE_DURATION("gfx", "vkGetImageMemoryRequirements", "image_id", metadata.identifier.value());
    // Dispatch through `vk_loader_` so tests can intercept via
    // `escher->device()->dispatch_loader()`.
    memory_requirements = vk_device_.getImageMemoryRequirements(image, vk_loader_);
  }

  // On virtual GPUs (Goldfish), `getImageMemoryRequirements()` queries the host GPU's tiled
  // image requirements rather than the guest VMO size, whereas
  // `ImageImporterImpl::ValidateImageForCollection()` validates the guest sysmem buffer size. On
  // non-virtual GPUs, the `vk::DeviceMemory` is backed directly by the Zircon VMO, so
  // `memory_requirements.size` must not exceed `per_buffer_bytes` (Sysmem's `raw_vmo_size`, which
  // includes driver `pad_*` padding such as Lavapipe's block padding).
  if (!is_virtual_gpu_ && memory_requirements.size > per_buffer_bytes) {
    FX_LOGS(ERROR) << "Memory requirements for client image exceed available memory: "
                   << memory_requirements.size << " " << per_buffer_bytes;
    return fit::error(ImportImageError::kImageTooLarge);
  }

  const uint32_t candidate_memory_types =
      memory_requirements.memoryTypeBits & properties.memoryTypeBits;
  if (candidate_memory_types == 0) {
    FX_LOGS(ERROR) << "No compatible Vulkan memory type for client image.";
    return fit::error(ImportImageError::kGpuImportFailed);
  }

  const uint32_t memory_type_index = escher::CountTrailingZeros(candidate_memory_types);
  const vk::StructureChain<vk::MemoryAllocateInfo, vk::ImportMemoryBufferCollectionFUCHSIA,
                           vk::MemoryDedicatedAllocateInfoKHR>
      alloc_info(vk::MemoryAllocateInfo()
                     .setAllocationSize(memory_requirements.size)
                     .setMemoryTypeIndex(memory_type_index),
                 vk::ImportMemoryBufferCollectionFUCHSIA()
                     .setCollection(vk_collection.vk_collection)
                     .setIndex(metadata.vmo_index),
                 vk::MemoryDedicatedAllocateInfoKHR().setImage(image));

  vk::DeviceMemory memory = nullptr;
  vk::Result alloc_result = vk::Result::eErrorUnknown;
  {
    TRACE_DURATION("gfx", "vkAllocateMemory", "image_id", metadata.identifier.value());
    alloc_result =
        vk_device_.allocateMemory(&alloc_info.get<vk::MemoryAllocateInfo>(), nullptr, &memory);
  }
  if (alloc_result != vk::Result::eSuccess) {
    FX_LOGS(ERROR) << "vkAllocateMemory failed: " << vk::to_string(alloc_result);
    return fit::error(ImportImageError::kGpuImportFailed);
  }

  escher::GpuMemPtr gpu_mem = escher::GpuMem::AdoptVkMemory(
      vk_device_, vk::DeviceMemory(memory), memory_requirements.size, /*needs_mapped_ptr=*/false);

  vk::Result bind_result = vk::Result::eErrorUnknown;
  {
    TRACE_DURATION("gfx", "vkBindImageMemory", "image_id", metadata.identifier.value());
    bind_result = vk_device_.bindImageMemory(image, gpu_mem->base(), gpu_mem->offset());
  }
  if (bind_result != vk::Result::eSuccess) {
    FX_LOGS(ERROR) << "vkBindImageMemory failed: " << vk::to_string(bind_result);
    return fit::error(ImportImageError::kGpuImportFailed);
  }

  escher::ImageInfo escher_image_info;
  escher_image_info.format = create_info.format;
  escher_image_info.width = create_info.extent.width;
  escher_image_info.height = create_info.extent.height;
  escher_image_info.usage = create_info.usage;
  escher_image_info.memory_flags = is_protected ? vk::MemoryPropertyFlagBits::eProtected
                                                : vk::MemoryPropertyFlagBits::eDeviceLocal;
  escher_image_info.is_external = true;
  escher_image_info.color_space = escher::FromSysmemColorSpace(
      static_cast<fuchsia_images2::ColorSpace>(properties.sysmemColorSpaceIndex.colorSpace));

  // Preserve the ICD-reported YCbCr component swizzle (for example, `r`/`b` swapped for `YV12`)
  // so `WrapGpuImage()` selects the matching immutable sampler.
  const vk::ComponentMapping ycbcr_components = escher::image_utils::IsYuvFormat(create_info.format)
                                                    ? properties.samplerYcbcrConversionComponents
                                                    : vk::ComponentMapping{};

  destroy_image_on_error.cancel();
  return fit::ok(std::make_unique<VkGpuImage>(
      vk_device_, metadata.identifier, main_dispatcher_, image, std::move(gpu_mem),
      escher_image_info, create_info.initialLayout, is_protected, ycbcr_components));
}

std::optional<vk::BufferCollectionFUCHSIA>
VkRenderer::SetConstraintsAndCreateVulkanBufferCollection(
    const GlobalBufferCollectionId collection_id,
    fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token,
    const BufferCollectionUsage usage, const std::optional<fuchsia_math::SizeU> size) {
  vk::BufferCollectionCreateInfoFUCHSIA bc_create_info;
  bc_create_info.collectionToken = token.TakeChannel().release();
  const auto create_collection_result = [&] {
    TRACE_DURATION("gfx", "vkCreateBufferCollectionFUCHSIA", "collection_id", collection_id);
    return vk_device_.createBufferCollectionFUCHSIA(bc_create_info, nullptr, vk_loader_);
  }();
  if (create_collection_result.result != vk::Result::eSuccess) {
    FX_LOGS(ERROR) << "Cannot create vulkan buffer collection: "
                   << vk::to_string(create_collection_result.result)
                   << "; The client may have invalidated the token.";
    return std::nullopt;
  }
  const vk::BufferCollectionFUCHSIA vk_collection = create_collection_result.value;

  vk::ImageConstraintsInfoFUCHSIA vk_image_constraints;
  const auto image_format_constraints = GetVulkanImageFormatConstraints(usage, size);
  // Readback images are CPU-visible transfer destinations blitted from an unprotected render
  // target, so they must not negotiate protected memory.
  const bool allow_protected =
      escher_->allow_protected_memory() && usage != BufferCollectionUsage::kReadback;
  vk_image_constraints.setFormatConstraints(image_format_constraints)
      .setFlags(allow_protected ? vk::ImageConstraintsInfoFlagBitsFUCHSIA::eProtectedOptional
                                : vk::ImageConstraintsInfoFlagsFUCHSIA{})
      .setBufferCollectionConstraints(
          vk::BufferCollectionConstraintsInfoFUCHSIA().setMinBufferCount(1u));

  const vk::Result set_constraints_result = [&] {
    TRACE_DURATION("gfx", "vkSetBufferCollectionImageConstraintsFUCHSIA", "collection_id",
                   collection_id);
    return vk_device_.setBufferCollectionImageConstraintsFUCHSIA(vk_collection,
                                                                 vk_image_constraints, vk_loader_);
  }();
  if (set_constraints_result != vk::Result::eSuccess) {
    FX_LOGS(ERROR) << "Cannot set vulkan constraints: " << vk::to_string(set_constraints_result)
                   << "; The client may have invalidated the token.";
    DestroyVulkanBufferCollection(collection_id, vk_collection);
    return std::nullopt;
  }

  return vk_collection;
}

std::optional<VkRenderer::AllocatedVulkanBufferCollection>
VkRenderer::GetAllocatedVulkanBufferCollection(
    const allocation::GlobalBufferCollectionId collection_id, const BufferCollectionUsage usage) {
  // Make sure that the collection that will back this image's memory
  // is actually registered with the renderer.
  std::pmr::unordered_map<GlobalBufferCollectionId, CollectionData>& collections =
      GetBufferCollectionsFor(usage);
  auto collection_itr = collections.find(collection_id);
  if (collection_itr == collections.end()) {
    FX_LOGS(WARNING) << "Collection with id " << collection_id << " does not exist.";
    return std::nullopt;
  }

  CollectionData& collection_data = collection_itr->second;
  // Runs only once per cold render-target or readback collection setup (never on client images or
  // steady-state frames). `fuchsia.sysmem2/BufferCollection` has no combined non-blocking
  // check-and-fetch call, so check allocation before fetching the collection info.
  if (!collection_data.image_constraints.has_value()) {
    // Check to see if the buffers are allocated and return `std::nullopt` if not.
    auto result = [&] {
      TRACE_DURATION("gfx", "VkRenderer::CheckAllBuffersAllocated", "collection_id", collection_id);
      return collection_data.collection->CheckAllBuffersAllocated();
    }();
    if (!result.ok()) {
      FX_LOGS(WARNING) << "Collection was not allocated (FIDL error): " << result.status_string();
      return std::nullopt;
    }
    if (result->is_error()) {
      FX_LOGS(WARNING) << "Collection was not allocated (framework error): "
                       << fidl::ToUnderlying(result->error_value());
      return std::nullopt;
    }

    auto wait_result = [&] {
      TRACE_DURATION("gfx", "VkRenderer::WaitForAllBuffersAllocated", "collection_id",
                     collection_id);
      return collection_data.collection->WaitForAllBuffersAllocated();
    }();
    if (!wait_result.ok()) {
      FX_LOGS(WARNING) << "WaitForAllBuffersAllocated failed (FIDL error): "
                       << wait_result.status_string();
      return std::nullopt;
    }
    if (wait_result->is_error()) {
      FX_LOGS(WARNING) << "WaitForAllBuffersAllocated failed (framework error): "
                       << fidl::ToUnderlying(wait_result->error_value());
      return std::nullopt;
    }
    if (!wait_result->value()->has_buffer_collection_info()) {
      FX_LOGS(ERROR) << "WaitForAllBuffersAllocated returned no buffer_collection_info.";
      return std::nullopt;
    }

    // Extract plain-data constraints without retaining `BufferCollectionInfo`, so every `vmo` and
    // `close_weak_asap` handle in the temporary natural object closes immediately. This runs once
    // per cold render-target or readback collection setup, so the brief natural conversion is
    // accepted to avoid duplicating wire extraction logic in
    // `ExtractValidatedSysmemImageConstraints()`.
    auto image_constraints = ExtractValidatedSysmemImageConstraints(
        fidl::ToNatural(wait_result->value()->buffer_collection_info()));
    if (!image_constraints.has_value()) {
      return std::nullopt;
    }
    collection_data.image_constraints = *image_constraints;
  }

  return AllocatedVulkanBufferCollection{
      .vk_collection = collection_data.vk_collection,
      .image_constraints = &*collection_data.image_constraints,
  };
}

escher::Rectangle2D GetNormalizedUvRect(const ResolvedLayer& layer) {
  const SrcToDest& geometry = layer.geometry;
  float w = 1.f;
  float h = 1.f;
  if (std::holds_alternative<ResolvedLayer::ImageContent>(layer.content)) {
    const auto& image = std::get<ResolvedLayer::ImageContent>(layer.content);
    w = static_cast<float>(image.width);
    h = static_cast<float>(image.height);
  }
  FX_DCHECK(w > 0.f && h > 0.f);

  const auto clamp = [](float v, float lo, float hi) { return (v < lo) ? lo : (hi < v) ? hi : v; };

  const bool use_full_image = geometry.src.width() <= 0.f || geometry.src.height() <= 0.f;
  const float u0 = use_full_image ? 0.f : clamp(geometry.src.x(), 0.f, w) / w;
  const float u1 =
      use_full_image ? 1.f : clamp(geometry.src.x() + geometry.src.width(), 0.f, w) / w;
  const float v0 = use_full_image ? 0.f : clamp(geometry.src.y(), 0.f, h) / h;
  const float v1 =
      use_full_image ? 1.f : clamp(geometry.src.y() + geometry.src.height(), 0.f, h) / h;

  std::array<glm::vec2, 4> normalized_uvs;
  switch (geometry.transform.enum_value()) {
    case types::RotateFlip::Enum::kIdentity:
      normalized_uvs = {glm::vec2(u0, v0), glm::vec2(u1, v0), glm::vec2(u1, v1), glm::vec2(u0, v1)};
      break;
    case types::RotateFlip::Enum::kReflectX:
      normalized_uvs = {glm::vec2(u0, v1), glm::vec2(u1, v1), glm::vec2(u1, v0), glm::vec2(u0, v0)};
      break;
    case types::RotateFlip::Enum::kReflectY:
      normalized_uvs = {glm::vec2(u1, v0), glm::vec2(u0, v0), glm::vec2(u0, v1), glm::vec2(u1, v1)};
      break;
    case types::RotateFlip::Enum::kRotateCcw180:
      normalized_uvs = {glm::vec2(u1, v1), glm::vec2(u0, v1), glm::vec2(u0, v0), glm::vec2(u1, v0)};
      break;
    case types::RotateFlip::Enum::kRotateCcw90:
      normalized_uvs = {glm::vec2(u1, v0), glm::vec2(u1, v1), glm::vec2(u0, v1), glm::vec2(u0, v0)};
      break;
    case types::RotateFlip::Enum::kRotateCcw90ReflectX:
      normalized_uvs = {glm::vec2(u0, v0), glm::vec2(u0, v1), glm::vec2(u1, v1), glm::vec2(u1, v0)};
      break;
    case types::RotateFlip::Enum::kRotateCcw90ReflectY:
      normalized_uvs = {glm::vec2(u1, v1), glm::vec2(u1, v0), glm::vec2(u0, v0), glm::vec2(u0, v1)};
      break;
    case types::RotateFlip::Enum::kRotateCcw270:
      normalized_uvs = {glm::vec2(u0, v1), glm::vec2(u0, v0), glm::vec2(u1, v0), glm::vec2(u1, v1)};
      break;
  }

  return {glm::vec2(geometry.dest.x(), geometry.dest.y()),
          glm::vec2(geometry.dest.width(), geometry.dest.height()), normalized_uvs};
}

fpromise::promise<> VkRenderer::ImportBufferCollection(
    GlobalBufferCollectionId collection_id,
    fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
    fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> buffer_collection_token,
    BufferCollectionUsage usage, std::optional<fuchsia_math::SizeU> size) {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());
  FX_CHECK(usage != BufferCollectionUsage::kClientImage);
  FX_DCHECK(collection_id != allocation::kInvalidId);
  FX_DCHECK(buffer_collection_token.is_valid());
  const trace_flow_id_t flow_id = TRACE_NONCE();
  TRACE_DURATION("gfx", "flatland::VkRenderer::ImportBufferCollection[begin]");
  TRACE_FLOW_BEGIN("gfx", "flatland::VkRenderer::ImportBufferCollection", flow_id);

  fidl::Arena arena;
  std::array<zx_rights_t, 1> rights_attenuation_masks{ZX_RIGHT_SAME_RIGHTS};
  fidl::WireClient<fuchsia_sysmem2::BufferCollectionToken> token{std::move(buffer_collection_token),
                                                                 async_get_default_dispatcher()};
  return fidl_fpromise::as_promise<void, void>(
      token->DuplicateSync(
          fuchsia_sysmem2::wire::BufferCollectionTokenDuplicateSyncRequest::Builder(arena)
              .rights_attenuation_masks(
                  fidl::VectorView<zx_rights_t>::FromExternal(rights_attenuation_masks))
              .Build()),
      // TODO(https://fxbug.dev/502763366): Scenic assumes immortality of VkRenderer.
      [this, token = std::move(token), collection_id, &sysmem_allocator, usage, size, flow_id](
          auto& result, auto completer) mutable {
        TRACE_DURATION("gfx", "flatland::VkRenderer::ImportBufferCollection[end]");
        TRACE_FLOW_END("gfx", "flatland::VkRenderer::ImportBufferCollection", flow_id);
        // The caller dropped the promise, so the collection is not registered. Each token is
        // released before it is closed so that sysmem does not fail the client's shared collection.
        if (completer.was_canceled()) {
          if (result.ok() && result->has_tokens()) {
            for (auto& dup_token : result->tokens()) {
              (void)fidl::WireCall(dup_token)->Release();
            }
          }
          (void)token->Release();
          return;
        }
        if (!result.ok() || !result->has_tokens()) {
          FX_LOGS(ERROR) << "ImportBufferCollection failed to duplicate token: "
                         << result.status_string();
          completer.complete_error();
          return;
        }
        FX_DCHECK(result->tokens().size() == 1);
        auto vulkan_token = std::move(result->tokens()[0]);

        fidl::WireSyncClient<fuchsia_sysmem2::BufferCollection> buffer_collection =
            CreateBufferCollectionPtrWithEmptyConstraints(sysmem_allocator,
                                                          *token.UnbindMaybeGetEndpoint());
        if (!buffer_collection) {
          FX_LOGS(ERROR) << "ImportBufferCollection failed to create buffer collection.";
          completer.complete_error();
          return;
        }

        // Use a name with a priority that's greater than the vulkan implementation, but less
        // than what any client would use.
        fidl::Arena arena;
        fidl::OneWayStatus status = buffer_collection->SetName(
            fuchsia_sysmem2::wire::NodeSetNameRequest::Builder(arena)
                .priority(10u)
                .name(GetNextBufferCollectionIdString(GetImageName(usage)))
                .Build());
        if (!status.ok()) {
          FX_LOGS(ERROR) << "ImportBufferCollection failed to set buffer collection name.";
          completer.complete_error();
          return;
        }

        auto vk_collection = SetConstraintsAndCreateVulkanBufferCollection(
            collection_id, std::move(vulkan_token), usage, size);
        if (!vk_collection) {
          FX_LOGS(ERROR) << "ImportBufferCollection failed to create vulkan buffer collection.";
          completer.complete_error();
          return;
        }

        std::pmr::unordered_map<GlobalBufferCollectionId, CollectionData>& collections =
            GetBufferCollectionsFor(usage);
        const auto [_, emplace_success] = collections.emplace(
            collection_id, CollectionData{.collection = std::move(buffer_collection),
                                          .vk_collection = *vk_collection});
        if (!emplace_success) {
          FX_LOGS(WARNING) << "ImportBufferCollection failed to store buffer collection, "
                              "because an entry already existed for "
                           << collection_id;
          DestroyVulkanBufferCollection(collection_id, *vk_collection);
          completer.complete_error();
          return;
        }

        completer.complete_ok();
      });
}

void VkRenderer::ReleaseBufferCollection(GlobalBufferCollectionId collection_id,
                                         BufferCollectionUsage usage) {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());
  FX_CHECK(usage != BufferCollectionUsage::kClientImage);
  TRACE_DURATION("gfx", "flatland::VkRenderer::ReleaseBufferCollection");

  std::pmr::unordered_map<GlobalBufferCollectionId, CollectionData>& collections =
      GetBufferCollectionsFor(usage);
  const auto collection_itr = collections.find(collection_id);

  // If the collection is not in the map, then there's nothing to do.
  if (collection_itr == collections.end()) {
    FX_LOGS(WARNING) << "Attempting to release a non-existent buffer collection.";
    return;
  }

  DestroyVulkanBufferCollection(collection_id, collection_itr->second.vk_collection);

  fidl::OneWayStatus result = collection_itr->second.collection->Release();
  // AttachToken failure causes ZX_ERR_PEER_CLOSED.
  if (!result.ok() && result.status() != ZX_ERR_PEER_CLOSED) {
    FX_LOGS(ERROR) << "Error when closing buffer collection: " << result.status_string();
  }

  collections.erase(collection_itr);
}

bool VkRenderer::ImageIsAlreadyRegisteredForUsage(const allocation::GlobalImageId image_id,
                                                  const BufferCollectionUsage usage) {
  switch (usage) {
    case BufferCollectionUsage::kRenderTarget:
      return render_target_map_.find(image_id) != render_target_map_.end();
    case BufferCollectionUsage::kReadback:
      return readback_image_map_.find(image_id) != readback_image_map_.end();
    default:
      FX_NOTREACHED();
      return false;
  }
}
bool VkRenderer::ImportRenderTargetImage(const allocation::ImageMetadata& metadata,
                                         const AllocatedVulkanBufferCollection& collection) {
  const bool needs_readback =
      readback_collections_.find(metadata.collection_id) != readback_collections_.end();

  // Image usage flags need to be modified if the client needs to read back from the render target.
  const vk::ImageUsageFlags kRenderTargetReadbackFlags =
      needs_readback ? vk::ImageUsageFlagBits::eTransferSrc : vk::ImageUsageFlags();
  // TODO(https://fxbug.dev/431797024): Scenic decides at startup whether to show the debug overlay
  // or not; it cannot be toggled dynamically at runtime.  If we knew that here, we could decide to
  // omit this flag.
  const vk::ImageUsageFlags kRenderTargetDebugFontFlags = vk::ImageUsageFlagBits::eTransferDst;

  const vk::ImageUsageFlags kRenderTargetFlags =
      escher::RectangleCompositor::kRenderTargetUsageFlags | kRenderTargetReadbackFlags |
      kRenderTargetDebugFontFlags;
  const auto image =
      ExtractImage(metadata, BufferCollectionUsage::kRenderTarget, collection, kRenderTargetFlags);
  if (!image) {
    FX_LOGS(ERROR) << "Could not extract render target.";
    return false;
  }
  if (image->use_protected_memory() && readback_image_map_.contains(metadata.identifier)) {
    FX_LOGS(ERROR) << "Cannot pair protected render target with readback image (image_id="
                   << metadata.identifier << ").";
    return false;
  }

  image->set_swapchain_layout(vk::ImageLayout::eColorAttachmentOptimal);
  auto depth_texture = CreateDepthTexture(escher_.get(), image);
  if (!depth_texture) {
    FX_LOGS(ERROR) << "Could not create depth texture.";
    return false;
  }

  auto output_image_view = escher::ImageView::New(image);
  auto framebuffer = compositor_.CreateFramebuffer(output_image_view, depth_texture);

  if (!framebuffer) {
    FX_LOGS(ERROR) << "Could not create framebuffer.";
    return false;
  }

  render_target_map_[metadata.identifier] = RenderTarget{
      .image = std::move(image),
      .framebuffer = std::move(framebuffer),
      .color_conversion_framebuffer = nullptr,
  };
  return true;
}

bool VkRenderer::ImportReadbackImage(const allocation::ImageMetadata& metadata,
                                     const AllocatedVulkanBufferCollection& collection) {
  const escher::ImagePtr readback_image = ExtractImage(
      metadata, BufferCollectionUsage::kReadback, collection, vk::ImageUsageFlagBits::eTransferDst);
  if (!readback_image) {
    FX_LOGS(ERROR) << "Could not extract readback image.";
    return false;
  }
  if (readback_image->use_protected_memory()) {
    FX_LOGS(ERROR) << "Cannot import protected memory as readback image (image_id="
                   << metadata.identifier << ").";
    return false;
  }
  if (const auto rt_it = render_target_map_.find(metadata.identifier);
      rt_it != render_target_map_.end() && rt_it->second.image->use_protected_memory()) {
    FX_LOGS(ERROR) << "Cannot pair readback image with protected render target (image_id="
                   << metadata.identifier << ").";
    return false;
  }

  readback_image_map_[metadata.identifier] = readback_image;
  return true;
}

fpromise::promise<> VkRenderer::ImportBufferImage(const allocation::ImageMetadata& metadata,
                                                  const BufferCollectionUsage usage) {
  TRACE_DURATION("gfx", "flatland::VkRenderer::ImportBufferImage");
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());
  FX_CHECK(usage != BufferCollectionUsage::kClientImage);

  if (!IsValidImage(metadata)) {
    return fpromise::make_error_promise();
  }

  const auto collection = GetAllocatedVulkanBufferCollection(metadata.collection_id, usage);
  if (!collection) {
    return fpromise::make_error_promise();
  }
  FX_DCHECK(collection->image_constraints != nullptr);
  if (const auto violation =
          ValidateImageMetadataAgainstConstraints(metadata, *collection->image_constraints);
      violation.has_value()) {
    LogImageConstraintViolation(*violation, metadata, *collection->image_constraints);
    return fpromise::make_error_promise();
  }

  if (ImageIsAlreadyRegisteredForUsage(metadata.identifier, usage)) {
    FX_LOGS(WARNING) << "An image with identifier " << metadata.identifier.value()
                     << " has already been registered for usage: " << static_cast<uint32_t>(usage);
    return fpromise::make_error_promise();
  }

  bool import_result = false;
  switch (usage) {
    case BufferCollectionUsage::kRenderTarget: {
      import_result = ImportRenderTargetImage(metadata, *collection);
      break;
    }
    case BufferCollectionUsage::kReadback: {
      import_result = ImportReadbackImage(metadata, *collection);
      break;
    }
    default:
      ZX_PANIC("Unexpected BufferCollectionUsage");
  }
  return import_result ? fpromise::make_ok_promise() : fpromise::make_error_promise();
}

void VkRenderer::ReleaseBufferImage(allocation::GlobalImageId image_id) {
  // Only called from the main thread.
  TRACE_DURATION("gfx", "flatland::VkRenderer::ReleaseBufferImage");
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());
  FX_DCHECK(image_id != allocation::kInvalidImageId);

  render_target_map_.erase(image_id);
  // A readback image may be registered without a render target, e.g. when
  // `ScreenCaptureBufferCollectionImporter` rolls back a failed fallback render target import.
  readback_image_map_.erase(image_id);
}

escher::ImagePtr VkRenderer::ExtractImage(const allocation::ImageMetadata& metadata,
                                          const BufferCollectionUsage bc_usage,
                                          const AllocatedVulkanBufferCollection& collection,
                                          const vk::ImageUsageFlags image_usage,
                                          const bool readback) {
  // Render-target and readback image-extraction path; `CreateGpuImage()` is the
  // authoritative client-image copy (image_import/DESIGN.md#renderer-contract).
  // Only called from the main thread.
  TRACE_DURATION("gfx", "VkRenderer::ExtractImage");
  const uint64_t image_id = metadata.identifier.value();

  // Grab the collection Properties from Vulkan.
  // TODO(https://fxbug.dev/42053219): Add unittests to cover the case where sysmem client
  // token gets invalidated when importing images.
  const auto properties_results = [&] {
    TRACE_DURATION("gfx", "vkGetBufferCollectionPropertiesFUCHSIA", "image_id", image_id);
    return vk_device_.getBufferCollectionPropertiesFUCHSIA(collection.vk_collection, vk_loader_);
  }();
  if (properties_results.result != vk::Result::eSuccess) {
    FX_LOGS(WARNING) << "Could not get buffer collection properties: "
                     << vk::to_string(properties_results.result);
    return nullptr;
  }
  const vk::BufferCollectionPropertiesFUCHSIA properties = properties_results.value;

  // Check the provided index against actually allocated number of buffers.
  if (properties.bufferCount <= metadata.vmo_index) {
    FX_LOGS(ERROR) << "Specified vmo index is out of bounds: " << metadata.vmo_index;
    return nullptr;
  }

  // Check if allocated buffers are backed by protected memory.
  const bool is_protected =
      (vk_physical_device_memory_properties_
           .memoryTypes[escher::CountTrailingZeros(properties.memoryTypeBits)]
           .propertyFlags &
       vk::MemoryPropertyFlagBits::eProtected) == vk::MemoryPropertyFlagBits::eProtected;

  // Setup the create info Fuchsia extension.
  vk::BufferCollectionImageCreateInfoFUCHSIA collection_image_info;
  collection_image_info.collection = collection.vk_collection;
  collection_image_info.index = metadata.vmo_index;

  // Setup the create info.
  const auto kSupportedImageFormats = GetSupportedImageFormatsForBufferCollectionUsage(bc_usage);

  // The same list of formats was provided when specifying constraints in
  // `ImportBufferCollection()`; `createInfoIndex` is the index into the list, in the same order
  // that it was provided.
  FX_DCHECK(properties.createInfoIndex < kSupportedImageFormats.size());
  const vk::Format pixel_format = kSupportedImageFormats[properties.createInfoIndex].vk_format;
  vk::ImageCreateInfo create_info =
      escher::RectangleCompositor::GetDefaultImageConstraints(pixel_format, image_usage);
  create_info.extent = vk::Extent3D{metadata.width, metadata.height, 1};
  create_info.setPNext(&collection_image_info);
  if (is_protected) {
    create_info.flags |= vk::ImageCreateFlagBits::eProtected;
  }

  // Create the VK Image, return nullptr if this fails.
  const auto image_result = [&] {
    TRACE_DURATION("gfx", "vkCreateImage", "image_id", image_id);
    return vk_device_.createImage(create_info);
  }();
  if (image_result.result != vk::Result::eSuccess) {
    FX_LOGS(ERROR) << "VkCreateImage failed: " << vk::to_string(image_result.result);
    return nullptr;
  }
  const vk::Image image = image_result.value;
  auto destroy_image_on_error = fit::defer([this, image, image_id] {
    TRACE_DURATION("gfx", "vkDestroyImage", "image_id", image_id);
    vk_device_.destroyImage(image, nullptr);
  });

  // Now we have to allocate VK memory for the image. This memory is going to come from
  // the imported buffer collection's vmo.
  const auto memory_requirements = [&] {
    TRACE_DURATION("gfx", "vkGetImageMemoryRequirements", "image_id", image_id);
    // Dispatch through `vk_loader_` so tests can intercept via
    // `escher->device()->dispatch_loader()`.
    return vk_device_.getImageMemoryRequirements(image, vk_loader_);
  }();
  // On virtual GPUs (Goldfish), `getImageMemoryRequirements()` queries the host GPU's tiled
  // image requirements rather than the guest VMO size, whereas
  // `ValidateImageMetadataAgainstConstraints()` validates the guest sysmem buffer size. On
  // non-virtual GPUs, the `vk::DeviceMemory` is backed directly by the Zircon VMO, so
  // `memory_requirements.size` must not exceed `raw_vmo_size`.
  FX_DCHECK(collection.image_constraints != nullptr);
  const uint64_t raw_vmo_size = collection.image_constraints->raw_vmo_size();
  if (!is_virtual_gpu_ && memory_requirements.size > raw_vmo_size) {
    FX_LOGS(ERROR) << "Memory requirements for image exceed available memory: "
                   << memory_requirements.size << " " << raw_vmo_size;
    return nullptr;
  }
  const uint32_t memory_type_index =
      escher::CountTrailingZeros(memory_requirements.memoryTypeBits & properties.memoryTypeBits);
  const vk::StructureChain<vk::MemoryAllocateInfo, vk::ImportMemoryBufferCollectionFUCHSIA,
                           vk::MemoryDedicatedAllocateInfoKHR>
      alloc_info(vk::MemoryAllocateInfo()
                     .setAllocationSize(memory_requirements.size)
                     .setMemoryTypeIndex(memory_type_index),
                 vk::ImportMemoryBufferCollectionFUCHSIA()
                     .setCollection(collection.vk_collection)
                     .setIndex(metadata.vmo_index),
                 vk::MemoryDedicatedAllocateInfoKHR().setImage(image));
  vk::DeviceMemory memory = nullptr;
  const vk::Result err = [&] {
    TRACE_DURATION("gfx", "vkAllocateMemory", "image_id", image_id);
    // Dispatch through `vk_loader_` so tests can intercept via
    // `escher->device()->dispatch_loader()`.
    return vk_device_.allocateMemory(&alloc_info.get<vk::MemoryAllocateInfo>(), nullptr, &memory,
                                     vk_loader_);
  }();
  if (err != vk::Result::eSuccess) {
    FX_LOGS(ERROR) << "Could not successfully allocate memory: " << vk::to_string(err);
    return nullptr;
  }

  // `AdoptVkMemory()` hands ownership of the `vk::DeviceMemory` to Escher, as
  // Escher image creation requires.
  const auto gpu_mem =
      escher::GpuMem::AdoptVkMemory(vk_device_, vk::DeviceMemory(memory), memory_requirements.size,
                                    /*needs_mapped_ptr*/ false);

  // Create and return an escher image.
  escher::ImageInfo escher_image_info;
  escher_image_info.format = create_info.format;
  escher_image_info.width = create_info.extent.width;
  escher_image_info.height = create_info.extent.height;
  escher_image_info.usage = create_info.usage;
  escher_image_info.memory_flags = readback ? vk::MemoryPropertyFlagBits::eHostCoherent
                                            : vk::MemoryPropertyFlagBits::eDeviceLocal;
  if (create_info.flags & vk::ImageCreateFlagBits::eProtected) {
    escher_image_info.memory_flags = vk::MemoryPropertyFlagBits::eProtected;
  }
  escher_image_info.is_external = true;
  escher_image_info.color_space = escher::FromSysmemColorSpace(
      static_cast<fuchsia_images2::ColorSpace>(properties.sysmemColorSpaceIndex.colorSpace));
  // TODO(https://fxbug.dev/580156981): Bind memory directly and adopt via AdoptBoundVkImage().
  destroy_image_on_error.cancel();
  return escher::impl::NaiveImage::AdoptVkImage(escher_->resource_recycler(), escher_image_info,
                                                image, std::move(gpu_mem),
                                                create_info.initialLayout);
}

void VkRenderer::Render(const ImageMetadata& render_target, std::span<const ResolvedLayer> layers,
                        const RenderArgs& render_args) {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());
  TRACE_DURATION("gfx", "VkRenderer::Render");

  utils::PmrStackArena<8192> arena;

  // Grab the output image and framebuffer. If `output_image` is backed by protected memory, render
  // using a protected `escher::Frame`; otherwise replace any protected layer with black below.
  const auto target_it = render_target_map_.find(render_target.identifier);
  FX_CHECK(target_it != render_target_map_.end());
  auto& target = target_it->second;
  const auto& output_image = target.image;

  if (render_args.apply_color_conversion && !target.color_conversion_framebuffer) {
    escher::ImagePtr matching_transient_image = nullptr;
    for (const auto& [id, rt] : render_target_map_) {
      if (rt.color_conversion_framebuffer) {
        auto candidate =
            escher::RectangleCompositor::GetTransientImage(rt.color_conversion_framebuffer);
        if (escher::RectangleCompositor::CanShareTransientImage(candidate, output_image)) {
          matching_transient_image = std::move(candidate);
          break;
        }
      }
    }
    auto output_image_view = escher::ImageView::New(output_image);
    auto depth_texture = CreateDepthTexture(escher_.get(), output_image);
    if (depth_texture) {
      target.color_conversion_framebuffer = compositor_.CreateColorConversionFramebuffer(
          std::move(output_image_view), std::move(depth_texture),
          std::move(matching_transient_image));
    }
  }

  const auto& framebuffer =
      render_args.apply_color_conversion ? target.color_conversion_framebuffer : target.framebuffer;
  if (!framebuffer) {
    FX_LOGS(ERROR) << "Framebuffer is null; skipping render.";
    return;
  }
  const bool render_in_protected_mode = output_image->use_protected_memory();

  TRACE_DURATION_BEGIN("gfx", "VkRenderer::Render[transform_display_list]");
  std::pmr::vector<escher::Rectangle2D> normalized_rects(arena.resource());
  std::pmr::vector<escher::TexturePtr> textures(arena.resource());
  std::pmr::vector<escher::RectangleCompositor::ColorData> color_data(arena.resource());
  std::pmr::vector<VkGpuImage*> slots_to_transition(arena.resource());
  normalized_rects.reserve(layers.size());
  textures.reserve(layers.size());
  color_data.reserve(layers.size());
  slots_to_transition.reserve(layers.size());
  for (const auto& layer : layers) {
    escher::TexturePtr texture_ptr;

    if (std::holds_alternative<ResolvedLayer::ImageContent>(layer.content)) {
      const auto& img_content = std::get<ResolvedLayer::ImageContent>(layer.content);
      FX_CHECK(img_content.image != nullptr);
      const ImportWord word = img_content.image->word();
      FX_DCHECK(IsReadyForGpuComposition(word));
      // Both `word.released` (`ReleaseImage()` called, main-thread cleanup pending)
      // and `word.gpu == ImportState::kReleased` (main-thread cleanup or
      // `StopOnMain()` destroyed the GPU slot) mean the image must not be sampled.
      if (word.released || word.gpu == ImportState::kReleased) {
        continue;
      }
      if (word.gpu == ImportState::kFailed) {
        if (img_content.image->ClaimGpuOmissionLog()) {
          const auto err = img_content.image->gpu_error();
          FX_LOGS(WARNING) << "Omitting image_id=" << img_content.image->id().value()
                           << " (collection_id=" << img_content.image->metadata().collection_id
                           << ") from GPU composition because GPU import failed ("
                           << (err ? ImportImageErrorString(*err) : "unknown") << ").";
        }
        if (render_args.omitted_layer_counts != nullptr) {
          ++(*render_args.omitted_layer_counts)[OmittedLayerTracker::ReasonIndex(
              OmittedLayerReason::kGpuImportFailed)];
        }
        continue;
      }

      auto* slot = static_cast<VkGpuImage*>(img_content.image->gpu_image());
      FX_CHECK(slot != nullptr);
      // An unprotected frame must not touch protected memory: emit black
      // without wrapping or layout-transitioning the slot.
      if (!render_in_protected_mode && slot->is_protected) {
        normalized_rects.push_back(GetNormalizedUvRect(layer));
        textures.emplace_back(white_texture_);
        color_data.emplace_back(kProtectedReplacementColorInRGBA,
                                escher::RectangleCompositor::Opacity::Opaque);
        continue;
      }
      if (!slot->texture) {
        WrapGpuImage(*slot, img_content.image->id());
      }
      if (!slot->layout_transitioned) {
        slots_to_transition.push_back(slot);
      }
      texture_ptr = slot->texture;
    } else {
      texture_ptr = white_texture_;
    }

    normalized_rects.push_back(GetNormalizedUvRect(layer));
    textures.push_back(std::move(texture_ptr));

    glm::vec4 multiply(layer.multiply_color[0], layer.multiply_color[1], layer.multiply_color[2],
                       layer.multiply_color[3]);
    if (std::holds_alternative<ResolvedLayer::SolidColorContent>(layer.content)) {
      const auto& solid = std::get<ResolvedLayer::SolidColorContent>(layer.content);
      multiply.r *= solid.color[0];
      multiply.g *= solid.color[1];
      multiply.b *= solid.color[2];
      multiply.a *= solid.color[3];
    }
    escher::RectangleCompositor::Opacity opacity;
    switch (layer.blend_mode.enum_value()) {
      case BlendMode::Enum::kReplace:
        opacity = escher::RectangleCompositor::Opacity::Opaque;
        break;
      case BlendMode::Enum::kPremultipliedAlpha:
        opacity = escher::RectangleCompositor::Opacity::Translucent;
        break;
      case BlendMode::Enum::kStraightAlpha:
        opacity = escher::RectangleCompositor::Opacity::NonPremultipliedTranslucent;
        break;
    }
    color_data.emplace_back(multiply, opacity);
  }
  TRACE_DURATION_END("gfx", "VkRenderer::Render[transform_display_list]");

  // Protected command buffers may read unprotected memory, so a protected frame can sample
  // unprotected client textures, but Vulkan forbids a protected command buffer from writing to
  // unprotected memory and treats an image layout transition as a write access. Transition any
  // newly sampled unprotected slots in a separate unprotected command buffer submitted to the same
  // main queue before creating and submitting the protected `escher::Frame`.
  if (render_in_protected_mode) {
    escher::CommandBufferPtr unprotected_command_buffer;
    for (VkGpuImage* slot : slots_to_transition) {
      if (!slot->is_protected && !slot->layout_transitioned) {
        if (!unprotected_command_buffer) {
          unprotected_command_buffer =
              escher::CommandBuffer::NewForGraphics(escher_.get(), /*use_protected_memory=*/false);
        }
        unprotected_command_buffer->TransitionImageLayout(slot->texture->image(),
                                                          vk::ImageLayout::eUndefined,
                                                          vk::ImageLayout::eShaderReadOnlyOptimal);
        slot->layout_transitioned = true;
        ++layout_transitions_for_testing_;
      }
    }
    const vk::Queue submit_queue = fail_unprotected_transition_submit_for_testing_
                                       ? vk::Queue()
                                       : escher_->device()->vk_main_queue();
    if (unprotected_command_buffer && !unprotected_command_buffer->Submit(submit_queue, nullptr)) {
      FX_LOGS(ERROR) << "VkRenderer::Render: failed to submit unprotected layout transitions; "
                        "skipping render.";
      // Clear `layout_transitioned` so a subsequent `Render()` retries the `eUndefined` to
      // `eShaderReadOnlyOptimal` barrier (`CommandBuffer::TransitionImageLayout()` does not
      // read `Image::layout()`, and returning early skips `DrawBatch()` / `BindTexture()`).
      for (VkGpuImage* slot : slots_to_transition) {
        if (!slot->is_protected && slot->layout_transitioned) {
          slot->layout_transitioned = false;
          --layout_transitions_for_testing_;
        }
      }
      return;
    }
  }

  // Escher's `Frame` class acts as a command buffer manager that we use to create a
  // command buffer and submit it to the device queue once we are done.
  const auto frame = escher_->NewFrame(
      "flatland::VkRenderer", ++frame_number_, /*enable_gpu_logging=*/false,
      /*requested_type=*/escher::CommandBuffer::Type::kGraphics, render_in_protected_mode);
  auto command_buffer = frame->cmds();
  if (disable_lazy_pipeline_creation_) {
    command_buffer->DisableLazyPipelineCreation();
  }

  // Recheck `layout_transitioned` because one slot can appear in several layers, and in a
  // protected frame unprotected slots were already transitioned above
  // (see https://fxbug.dev/42129471 on external image transitions).
  for (VkGpuImage* slot : slots_to_transition) {
    if (!slot->layout_transitioned) {
      FX_DCHECK(slot->is_protected == render_in_protected_mode);
      command_buffer->impl()->TransitionImageLayout(slot->texture->image(),
                                                    vk::ImageLayout::eUndefined,
                                                    vk::ImageLayout::eShaderReadOnlyOptimal);
      slot->layout_transitioned = true;
      ++layout_transitions_for_testing_;
    }
  }

  // Compute tile-aligned partial render areas if this render target already holds valid pixels
  // rendered with the same color-conversion mode. Partial rendering is disabled when
  // `display_frame_number` is set because the debug frame-counter overlay blits directly onto
  // `output_image` outside `damage_rects` and would otherwise leave stale digits from prior frames.
  std::pmr::vector<vk::Rect2D> aligned_render_areas(arena.resource());
  if (target.initialized &&
      render_args.apply_color_conversion == target.last_apply_color_conversion &&
      !render_args.damage_rects.empty() && !render_args.display_frame_number.has_value()) {
    const vk::Extent2D granularity = framebuffer->render_pass()->render_area_granularity();
    aligned_render_areas = ComputeAlignedDamageRenderAreas(
        render_args.damage_rects, vk::Extent2D{output_image->width(), output_image->height()},
        granularity, arena.resource());
  }
  const bool use_partial_render = !aligned_render_areas.empty();

  // Transition to eColorAttachmentOptimal for rendering.  Note the src queue family is FOREIGN,
  // since we assume that this image was previously presented to the display controller.
  // When doing a partial update on an already-initialized render target, transition from `eGeneral`
  // so undamaged pixels outside `aligned_render_areas` are preserved. Use `ImageBarrier()` with
  // `eTopOfPipe` and an empty `src_access` mask rather than `TransitionImageLayout(eGeneral, ...)`
  // so this acquire barrier does not stall `eColorAttachmentOutput` behind earlier compute work.
  auto render_image_layout = vk::ImageLayout::eColorAttachmentOptimal;
  const vk::ImageLayout old_layout =
      use_partial_render ? vk::ImageLayout::eGeneral : vk::ImageLayout::eUndefined;
  last_acquire_old_layout_for_testing_ = old_layout;
  if (use_partial_render) {
    command_buffer->ImageBarrier(
        output_image, old_layout, render_image_layout, vk::PipelineStageFlagBits::eTopOfPipe,
        vk::AccessFlags(), vk::PipelineStageFlagBits::eColorAttachmentOutput,
        vk::AccessFlagBits::eColorAttachmentRead | vk::AccessFlagBits::eColorAttachmentWrite,
        VK_QUEUE_FAMILY_FOREIGN_EXT, escher_->device()->vk_main_queue_family());
  } else {
    command_buffer->impl()->TransitionImageLayout(output_image, old_layout, render_image_layout,
                                                  VK_QUEUE_FAMILY_FOREIGN_EXT,
                                                  escher_->device()->vk_main_queue_family());
  }

  // Now the compositor can finally draw.
  compositor_.DrawBatch(command_buffer, normalized_rects, textures, color_data, framebuffer,
                        aligned_render_areas);
  // If `display_frame_number` is set, the debug overlay below blits outside `damage_rects`, so
  // force a full-frame render if a subsequent frame disables the overlay.
  target.initialized = !render_args.display_frame_number.has_value();
  target.last_apply_color_conversion = render_args.apply_color_conversion;

  if (render_args.display_frame_number.has_value()) {
    // Prepare string and positioning for frame counter overlay.
    const uint64_t frame_number = render_args.display_frame_number.value();

    constexpr int32_t kGlyphScale = 4;
    constexpr int32_t kXOffsetFromCenter = 100;
    const auto frame_number_string = std::to_string(frame_number);
    const int32_t x_offset = ((static_cast<int32_t>(output_image->width()) -
                               (static_cast<int32_t>(frame_number_string.length()) * kGlyphScale *
                                static_cast<int32_t>(escher::DebugFont::kGlyphWidth))) /
                              2) +
                             kXOffsetFromCenter;

    // Transition the output image layout so that we can blit into it.
    command_buffer->impl()->TransitionImageLayout(
        output_image, render_image_layout, vk::ImageLayout::eTransferDstOptimal,
        escher_->device()->vk_main_queue_family(), escher_->device()->vk_main_queue_family());
    render_image_layout = vk::ImageLayout::eTransferDstOptimal;

    GetDebugFont()->Blit(command_buffer, frame_number_string, output_image, {x_offset, 40}, 4);
  }

  const auto readback_image_it = readback_image_map_.find(render_target.identifier);
  // Copy to the readback image if there is a readback image.
  if (readback_image_it != readback_image_map_.end()) {
    BlitRenderTarget(command_buffer, output_image, &render_image_layout, readback_image_it->second,
                     render_target);
  }

  // Having drawn, we transition to eGeneral on the FOREIGN target queue, so that we can present the
  // the image to the display controller.
  command_buffer->impl()->TransitionImageLayout(
      output_image, render_image_layout, vk::ImageLayout::eGeneral,
      escher_->device()->vk_main_queue_family(), VK_QUEUE_FAMILY_FOREIGN_EXT);

  // Create vk::semaphores from the zx::events.
  std::vector<escher::SemaphorePtr> semaphores;
  if (!render_args.release_fences.empty()) {
    // Reserve room for the keepalive semaphore appended below when enabled (virtual GPUs).
    semaphores.reserve(render_args.release_fences.size() +
                       (keep_release_semaphores_alive_ ? 1 : 0));
  }
  for (const auto& fence_original : render_args.release_fences) {
    // Duplicate the caller's fence with `ZX_DEFAULT_EVENT_RIGHTS` (`ZX_RIGHT_TRANSFER`,
    // `ZX_RIGHT_DUPLICATE`, `ZX_RIGHT_WAIT`, `ZX_RIGHT_INSPECT`, and `ZX_RIGHT_SIGNAL`), which
    // validates that `fence_original` is a valid handle possessing all rights required by
    // `AllocateAndImport()` and `vkImportSemaphoreZirconHandleFUCHSIA()`.
    zx::event fence_copy;
    if (const zx_status_t status = fence_original.duplicate(ZX_DEFAULT_EVENT_RIGHTS, &fence_copy);
        status != ZX_OK) {
      FX_LOGS(ERROR) << "VkRenderer::Render: failed to duplicate release fence with default event "
                        "rights: "
                     << zx_status_get_string(status);
      continue;
    }

    // Vulkan binary signal semaphores must be unsignaled when queued for device signaling
    // (VUID-vkQueueSubmit-pSignalSemaphores-00067).
    if (const zx_status_t status = fence_copy.signal(ZX_EVENT_SIGNALED, 0); status != ZX_OK) {
      FX_LOGS(ERROR) << "VkRenderer::Render: failed to unsignal release fence: "
                     << zx_status_get_string(status);
      continue;
    }

    auto sema = escher_->semaphore_pool()->AllocateAndImport(std::move(fence_copy));

    // Create a flow event that ends in the magma system driver.
    if (TRACE_ENABLED()) {
      TRACE_FLOW_BEGIN("gfx", "semaphore", sema->koid());
    }

    semaphores.emplace_back(std::move(sema));
  }

  // TODO(https://fxbug.dev/42174813): Semaphore lifetime should be guaranteed by Escher. This
  // wait is a workaround for the issue where we destroy semaphores before they are signalled.
  // Wait on a renderer-private keepalive event appended after caller release fences so that
  // callers closing or signaling their own event handles cannot cancel the wait or drop
  // semaphore references before the virtual GPU finishes signaling. Assumes the Goldfish
  // virtual-GPU ICD signals `VkSubmitInfo::pSignalSemaphores` in array order, so `keepalive_fence`
  // signaling implies all preceding caller semaphores have finished signaling.
  zx::event keepalive_fence;
  if (keep_release_semaphores_alive_ && !semaphores.empty()) {
    zx::event keepalive_fence_copy;
    if (zx::event::create(0, &keepalive_fence) == ZX_OK &&
        keepalive_fence.duplicate(ZX_RIGHT_SAME_RIGHTS, &keepalive_fence_copy) == ZX_OK) {
      semaphores.emplace_back(
          escher_->semaphore_pool()->AllocateAndImport(std::move(keepalive_fence_copy)));
    } else {
      keepalive_fence.reset();
    }
  }

  // Submit the commands and wait for them to finish.
  frame->EndFrame(semaphores, nullptr, /*skip_escher_cleanup=*/true);

  if (keepalive_fence.is_valid()) {
    TRACE_DURATION("gfx", "VkRenderer::Render[WaitOnce]");
    auto wait_it = pending_semaphore_waits_.emplace(
        pending_semaphore_waits_.end(), std::move(keepalive_fence), std::move(semaphores));
    const zx_status_t wait_status = wait_it->wait.Begin(
        async_get_default_dispatcher(),
        [this, wait_it](async_dispatcher_t*, async::WaitOnce*, zx_status_t,
                        const zx_packet_signal_t*) { pending_semaphore_waits_.erase(wait_it); });
    if (wait_status != ZX_OK) {
      FX_LOGS(ERROR) << "VkRenderer::Render: failed to begin wait on keepalive fence: "
                     << zx_status_get_string(wait_status);
      pending_semaphore_waits_.erase(wait_it);
    }
  }
}

void VkRenderer::SetColorConversionValues(const fidl::Array<float, 9>& coefficients,
                                          const fidl::Array<float, 3>& preoffsets,
                                          const fidl::Array<float, 3>& postoffsets) {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());

  // Coefficients are ordered like this:
  // | c0 c1 c2 0 |
  // | c3 c4 c5 0 |
  // | c6 c7 c8 0 |
  // |  0  0  0 1 |
  //
  // Note: GLM uses column-major memory layout.
  // clang-format off
  const float values[16] = {coefficients[0], coefficients[3], coefficients[6], 0,
                            coefficients[1], coefficients[4], coefficients[7], 0,
                            coefficients[2], coefficients[5], coefficients[8], 0,
                                          0,               0,               0, 1};
  // clang-format on
  const glm::mat4 glm_matrix = glm::make_mat4(values);
  const glm::vec4 glm_preoffsets(preoffsets[0], preoffsets[1], preoffsets[2], 0.0);
  const glm::vec4 glm_postoffsets(postoffsets[0], postoffsets[1], postoffsets[2], 0.0);
  compositor_.SetColorConversionParams({glm_matrix, glm_preoffsets, glm_postoffsets});
  for (auto& [id, target] : render_target_map_) {
    target.initialized = false;
  }
}

fuchsia_images2::PixelFormat VkRenderer::ChoosePreferredRenderTargetFormat(
    const std::vector<fuchsia_images2::PixelFormat>& available_formats) const {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());

  for (const auto& preferred_format : kSupportedRenderTargetImageFormats) {
    for (fuchsia_images2::PixelFormat format : available_formats) {
      const vk::Format vk_format = ConvertToVkFormat(format);
      if (vk_format == preferred_format.vk_format) {
        return format;
      }
    }
  }
  FX_DCHECK(false) << "Preferred format is not available.";
  return fuchsia_images2::PixelFormat::kInvalid;
}

bool VkRenderer::SupportsRenderInProtected() const {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());

  return escher_->allow_protected_memory();
}

bool VkRenderer::RequiresRenderInProtected(std::span<const ResolvedLayer> layers) const {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());

  for (const auto& layer : layers) {
    if (std::holds_alternative<ResolvedLayer::SolidColorContent>(layer.content)) {
      continue;
    }
    const auto& image = std::get<ResolvedLayer::ImageContent>(layer.content);
    FX_CHECK(image.image != nullptr);
    const ImportWord word = image.image->word();
    FX_DCHECK(IsReadyForGpuComposition(word));
    if (!word.released && word.gpu == ImportState::kReady) {
      const auto* slot = static_cast<const VkGpuImage*>(image.image->gpu_image());
      if (slot != nullptr && slot->is_protected) {
        return true;
      }
    }
  }
  return false;
}

void VkRenderer::WrapGpuImage(VkGpuImage& slot, GlobalImageId id) {
  TRACE_DURATION("gfx", "VkRenderer::WrapGpuImage", "image_id", id.value());
  escher::ImagePtr escher_image = escher::impl::NaiveImage::AdoptBoundVkImage(
      escher_->resource_recycler(), slot.image_info, slot.vk_image, std::move(slot.gpu_mem),
      slot.initial_layout);
  slot.vk_image = nullptr;

  escher::SamplerPtr sampler = escher::image_utils::IsYuvFormat(escher_image->format())
                                   ? escher_->sampler_cache()->ObtainYuvSampler(
                                         escher_image->format(), kDefaultFilter,
                                         escher_image->color_space(), slot.ycbcr_components)
                                   : escher_->sampler_cache()->ObtainSampler(kDefaultFilter);
  FX_DCHECK(escher::image_utils::IsYuvFormat(escher_image->format()) ? sampler->is_immutable()
                                                                     : !sampler->is_immutable());
  slot.texture = fxl::MakeRefCounted<escher::Texture>(escher_->resource_recycler(),
                                                      std::move(sampler), std::move(escher_image));
}

std::optional<vk::ImageLayout> VkRenderer::render_target_layout_for_testing(
    GlobalImageId image_id) const {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());

  const auto it = render_target_map_.find(image_id);
  if (it == render_target_map_.end()) {
    return std::nullopt;
  }
  return it->second.image->layout();
}

std::vector<zx_koid_t> VkRenderer::pending_semaphore_wait_koids_for_testing() const {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());

  std::vector<zx_koid_t> koids;
  koids.reserve(pending_semaphore_waits_.size());
  for (const auto& pending : pending_semaphore_waits_) {
    zx_info_handle_basic_t info = {};
    const zx_status_t status =
        pending.fence.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr);
    koids.push_back(status == ZX_OK ? info.koid : ZX_KOID_INVALID);
  }
  return koids;
}

bool VkRenderer::WaitIdle() {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());

  // TODO(https://fxbug.dev/599420541): On Goldfish and gfxstream virtual GPUs,
  // `vkDeviceWaitIdle()` forwards to the host encoder without draining `ResourceTracker`'s worker
  // pool tasks that signal imported Zircon semaphore events; only `vkQueueWaitIdle()` drains them.
  bool ok = true;
  if (is_virtual_gpu_) {
    ok = vk_main_queue_.waitIdle(vk_loader_) == vk::Result::eSuccess;
  }
  return (vk_device_.waitIdle(vk_loader_) == vk::Result::eSuccess) && ok;
}

void VkRenderer::WarmPipelineCache() {
  TRACE_DURATION("gfx", "VkRenderer::WarmPipelineCache");

  const auto depth_format = escher_->device()->caps().GetMatchingDepthStencilFormat().value;
  const auto immutable_samplers = utils::ImmutableSamplersForShaderWarmup(escher_, kDefaultFilter);
  for (const auto& output_format : kSupportedRenderTargetImageFormats) {
    // Depending on the memory types provided by the Vulkan implementation, separate versions of the
    // render-passes (and therefore pipelines) may be required for protected/non-protected memory.
    // Or not; if not, then the second call will simply use the ones that are already cached.
    compositor_.WarmPipelineCache(output_format.vk_format, vk::ImageLayout::eColorAttachmentOptimal,
                                  depth_format, immutable_samplers,
                                  /* use_protected_memory= */ true);
    compositor_.WarmPipelineCache(output_format.vk_format, vk::ImageLayout::eColorAttachmentOptimal,
                                  depth_format, immutable_samplers,
                                  /* use_protected_memory= */ false);
  }
}

void VkRenderer::BlitRenderTarget(escher::CommandBuffer* command_buffer,
                                  const escher::ImagePtr source_image,
                                  vk::ImageLayout* source_image_layout,
                                  const escher::ImagePtr dest_image,
                                  const ImageMetadata& metadata) {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());
  TRACE_DURATION("gfx", "VkRenderer::BlitRenderTarget");

  FX_DCHECK(command_buffer->use_protected_memory() == source_image->use_protected_memory());
  // Defense-in-depth: `ImportRenderTargetImage()` and `ImportReadbackImage()` reject pairing a
  // protected render target with a readback image under the same `GlobalImageId`, because Vulkan
  // forbids transitioning or blitting across mismatched protected-memory modes on a single command
  // buffer.
  FX_DCHECK(source_image->use_protected_memory() == dest_image->use_protected_memory());
  if (source_image->use_protected_memory() != dest_image->use_protected_memory()) {
    FX_LOGS(ERROR) << "VkRenderer::BlitRenderTarget: skipping blit due to protected-memory "
                      "mismatch (image_id="
                   << metadata.identifier << ").";
    return;
  }

  command_buffer->TransitionImageLayout(source_image, *source_image_layout,
                                        vk::ImageLayout::eTransferSrcOptimal);
  *source_image_layout = vk::ImageLayout::eTransferSrcOptimal;
  command_buffer->TransitionImageLayout(dest_image, vk::ImageLayout::eUndefined,
                                        vk::ImageLayout::eTransferDstOptimal);
  command_buffer->Blit(
      source_image, vk::Offset2D(0, 0), vk::Extent2D(metadata.width, metadata.height), dest_image,
      vk::Offset2D(0, 0), vk::Extent2D(metadata.width, metadata.height), kDefaultFilter);
}

std::pmr::unordered_map<GlobalBufferCollectionId, VkRenderer::CollectionData>&
VkRenderer::GetBufferCollectionsFor(const BufferCollectionUsage usage) {
  // Only called from the main thread.
  switch (usage) {
    case BufferCollectionUsage::kRenderTarget:
      return render_target_collections_;
    case BufferCollectionUsage::kReadback:
      return readback_collections_;
    default:
      ZX_PANIC("Unexpected BufferCollectionUsage");
  }
}

escher::DebugFont* VkRenderer::GetDebugFont() {
  if (!debug_font_) {
    auto gpu_uploader = escher::BatchGpuUploader::New(escher_, /*frame_trace_number*/ 0);
    FX_DCHECK(gpu_uploader);

    debug_font_ = escher::DebugFont::New(gpu_uploader.get(), escher_->image_cache());
    gpu_uploader->Submit();
  }
  return debug_font_.get();
}

}  // namespace flatland
