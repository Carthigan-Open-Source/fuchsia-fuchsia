// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_FLATLAND_RENDERER_VK_RENDERER_H_
#define SRC_UI_SCENIC_LIB_FLATLAND_RENDERER_VK_RENDERER_H_

#include <fidl/fuchsia.images2/cpp/fidl.h>
#include <fidl/fuchsia.sysmem2/cpp/wire.h>
#include <lib/async/cpp/wait.h>
#include <lib/zx/event.h>
#include <zircon/types.h>

#include <cstddef>
#include <list>
#include <memory>
#include <memory_resource>
#include <optional>
#include <span>
#include <unordered_map>
#include <utility>
#include <vector>

#include "src/ui/lib/escher/debug/debug_font.h"
#include "src/ui/lib/escher/flatland/rectangle_compositor.h"
#include "src/ui/lib/escher/vk/impl/framebuffer.h"
#include "src/ui/scenic/lib/allocation/buffer_collection_importer.h"
#include "src/ui/scenic/lib/allocation/id.h"
#include "src/ui/scenic/lib/flatland/buffers/util.h"
#include "src/ui/scenic/lib/flatland/image_import/oplock_participant.h"
#include "src/ui/scenic/lib/flatland/renderer/renderer.h"

namespace flatland {

using allocation::BufferCollectionUsage;
using allocation::GlobalBufferCollectionId;
using allocation::GlobalImageId;
using allocation::ImageMetadata;

// Helper function to normalize UV coordinates and build an escher::Rectangle2D from a
// ResolvedLayer.
escher::Rectangle2D GetNormalizedUvRect(const ResolvedLayer& layer);

// Returns pairwise-disjoint, granularity-aligned render areas covering `damage_rects` (at most 3).
// Returns an empty vector to signal that the caller should fall back to a full-frame render
// (e.g., when `damage_rects` is empty, all rects clamp to empty, or aligned area exceeds 70%).
// `resource` must be non-null and must outlive the returned `std::pmr::vector<vk::Rect2D>`.
std::pmr::vector<vk::Rect2D> ComputeAlignedDamageRenderAreas(
    std::span<const types::Rectangle> damage_rects, vk::Extent2D fb_extent,
    vk::Extent2D granularity, std::pmr::memory_resource* resource);

// Implementation of the Flatland Renderer interface that relies on Escher and
// by extension the Vulkan API.
//
// `ImportBufferCollection()`, `ReleaseBufferCollection()`, and `ImportBufferImage()` accept only
// `kRenderTarget` and `kReadback`; `kClientImage` aborts via `FX_CHECK` and is imported through
// `CreateGpuCollection()` / `CreateGpuImage()` via `ImageImporterImpl`
// (image_import/DESIGN.md#renderer-contract).
class VkRenderer final : public Renderer {
 public:
  explicit VkRenderer(escher::EscherWeakPtr escher);
  ~VkRenderer() override;

  // Main thread only (image_import/DESIGN.md#renderer-contract).
  fit::result<ImportImageError, std::unique_ptr<GpuCollection>> CreateGpuCollection(
      GlobalBufferCollectionId collection_id,
      fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token) override;

  // Safe from any thread; touches only plain Vulkan handles captured at
  // construction (image_import/DESIGN.md#renderer-contract).
  fit::result<ImportImageError, std::unique_ptr<GpuImage>> CreateGpuImage(
      const ImageMetadata& metadata, GpuCollection& collection, uint64_t per_buffer_bytes) override;

  // `Renderer`:
  // Only called from the main thread.
  //
  // Registration happens when sysmem replies to `DuplicateSync()`, whether or not the caller has
  // polled the promise by then. Destroying the promise before that reply cancels registration and
  // releases the sysmem tokens.
  fpromise::promise<> ImportBufferCollection(
      GlobalBufferCollectionId collection_id,
      fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
      fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> buffer_collection_token,
      BufferCollectionUsage usage, std::optional<fuchsia_math::SizeU> size) override;

  // `Renderer`:
  // Only called from the main thread.
  void ReleaseBufferCollection(GlobalBufferCollectionId collection_id,
                               BufferCollectionUsage usage) override;

  // `Renderer`:
  // Only called from the main thread.
  fpromise::promise<> ImportBufferImage(const ImageMetadata& metadata,
                                        BufferCollectionUsage usage) override;

  // `Renderer`:
  // Only called from the main thread.
  void ReleaseBufferImage(GlobalImageId image_id) override;

  // |Renderer|.
  // Only called from the main thread.
  void Render(const allocation::ImageMetadata& render_target, std::span<const ResolvedLayer> layers,
              const RenderArgs& render_args) override;

  // |Renderer|.
  // Only called from the main thread.
  void SetColorConversionValues(const fidl::Array<float, 9>& coefficients,
                                const fidl::Array<float, 3>& preoffsets,
                                const fidl::Array<float, 3>& postoffsets) override;

  // |Renderer|.
  // Only called from the main thread.
  fuchsia_images2::PixelFormat ChoosePreferredRenderTargetFormat(
      const std::vector<fuchsia_images2::PixelFormat>& available_formats) const override;

  // |Renderer|.
  // Only called from the main thread.
  bool SupportsRenderInProtected() const override;

  // |Renderer|.
  // Only called from the main thread.
  bool RequiresRenderInProtected(std::span<const ResolvedLayer> layers) const override;

  // Wait for all gpu operations to complete.
  // Only called from the main thread.
  bool WaitIdle();

  // |Renderer|.
  void WarmPipelineCache() override;

  // Determines whether |CommandBuffer::DisableLazyPipelineCreation()| is invoked on the command
  // buffers created within |Render()|.
  void set_disable_lazy_pipeline_creation(bool b) { disable_lazy_pipeline_creation_ = b; }

  uint32_t layout_transitions_for_testing() const { return layout_transitions_for_testing_; }
  std::optional<vk::ImageLayout> last_acquire_old_layout_for_testing() const {
    return last_acquire_old_layout_for_testing_;
  }
  std::optional<vk::ImageLayout> render_target_layout_for_testing(GlobalImageId image_id) const;

  void set_keep_release_semaphores_alive_for_testing(bool enabled) {
    keep_release_semaphores_alive_ = enabled;
  }
  void set_fail_unprotected_transition_submit_for_testing(bool enabled) {
    fail_unprotected_transition_submit_for_testing_ = enabled;
  }
  size_t pending_semaphore_waits_for_testing() const { return pending_semaphore_waits_.size(); }
  std::vector<zx_koid_t> pending_semaphore_wait_koids_for_testing() const;

 private:
  struct VkGpuCollection;
  struct VkGpuImage;

  void WrapGpuImage(VkGpuImage& slot, GlobalImageId id);

  // Wrapper struct to contain the sysmem collection handle, the vulkan buffer collection, and the
  // validated sysmem image constraints once allocation completes.
  struct CollectionData {
    fidl::WireSyncClient<fuchsia_sysmem2::BufferCollection> collection;
    vk::BufferCollectionFUCHSIA vk_collection;
    std::optional<ValidatedSysmemImageConstraints> image_constraints;
  };

  struct AllocatedVulkanBufferCollection {
    vk::BufferCollectionFUCHSIA vk_collection;
    const ValidatedSysmemImageConstraints* image_constraints = nullptr;
  };

  // Creates a vk::BufferCollectionFUCHSIA with the proper constraints set.
  // Returns std::nullopt on failure.
  std::optional<vk::BufferCollectionFUCHSIA> SetConstraintsAndCreateVulkanBufferCollection(
      GlobalBufferCollectionId collection_id,
      fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token, BufferCollectionUsage usage,
      std::optional<fuchsia_math::SizeU> size);

  // Finds the relevant vulkan buffer collection, verifies that it is allocated, and caches its
  // validated sysmem image constraints. Returns `std::nullopt` if the collection is missing, not
  // allocated, or has invalid sysmem settings. The returned `image_constraints` pointer remains
  // valid until `ReleaseBufferCollection()` erases `collection_id`.
  std::optional<AllocatedVulkanBufferCollection> GetAllocatedVulkanBufferCollection(
      allocation::GlobalBufferCollectionId collection_id, BufferCollectionUsage usage);

  bool ImportRenderTargetImage(const allocation::ImageMetadata& metadata,
                               const AllocatedVulkanBufferCollection& collection);
  bool ImportReadbackImage(const allocation::ImageMetadata& metadata,
                           const AllocatedVulkanBufferCollection& collection);

  // Creates an Escher `Image` from a sysmem collection VMO.
  escher::ImagePtr ExtractImage(const ImageMetadata& metadata, BufferCollectionUsage bc_usage,
                                const AllocatedVulkanBufferCollection& collection,
                                vk::ImageUsageFlags image_usage, bool readback = false);

  // Copies |source_image| into |dest_image|.
  void BlitRenderTarget(escher::CommandBuffer* command_buffer, escher::ImagePtr source_image,
                        vk::ImageLayout* source_image_layout, escher::ImagePtr dest_image,
                        const ImageMetadata& metadata);

  // Returns whether an image with |image_id| and |usage| is already registered.
  bool ImageIsAlreadyRegisteredForUsage(allocation::GlobalImageId image_id,
                                        BufferCollectionUsage usage);

  // Returns a reference to the appropriate map of buffer collections for |usage|.
  std::pmr::unordered_map<GlobalBufferCollectionId, CollectionData>& GetBufferCollectionsFor(
      BufferCollectionUsage usage);

  // Destroys `vk_collection` under a traced `vkDestroyBufferCollectionFUCHSIA` slice.
  void DestroyVulkanBufferCollection(GlobalBufferCollectionId collection_id,
                                     vk::BufferCollectionFUCHSIA vk_collection) const;

  // Return a lazily-initialized |DebugFont|.
  escher::DebugFont* GetDebugFont();

  // Escher is how we access Vulkan on the main thread.
  escher::EscherWeakPtr escher_;

  // `vk_device_`, `vk_main_queue_`, `is_virtual_gpu_`, and `vk_physical_device_memory_properties_`
  // are captured by value and `vk_loader_` as a `const` reference into
  // `escher_->device()->dispatch_loader()` at construction on main so worker
  // threads never dereference the `escher_` `fxl::WeakPtr`
  // (image_import/DESIGN.md#renderer-contract).
  vk::Device vk_device_;
  vk::Queue vk_main_queue_;
  const vk::detail::DispatchLoaderDynamic& vk_loader_;
  const bool is_virtual_gpu_;
  const vk::PhysicalDeviceMemoryProperties vk_physical_device_memory_properties_;

  // Vulkan rendering component.
  escher::RectangleCompositor compositor_;

  // Pool resource to back the polymorphic memory resource containers below. All access to the
  // containers and this resource runs on the main thread, so using an unsynchronized pool is safe.
  std::pmr::unsynchronized_pool_resource pool_resource_;

  std::pmr::unordered_map<GlobalBufferCollectionId, CollectionData> render_target_collections_;
  std::pmr::unordered_map<GlobalBufferCollectionId, CollectionData> readback_collections_;
  struct RenderTarget {
    escher::ImagePtr image;
    escher::impl::FramebufferPtr framebuffer;
    escher::impl::FramebufferPtr color_conversion_framebuffer;
    // True once `image` has been populated by a full-frame render and transitioned to `eGeneral`.
    // Partial damage rendering is enabled only when `initialized` is true, so transitioning from
    // `eGeneral` preserves valid prior pixels.
    bool initialized = false;
    // Tracks whether `image`'s existing pixels were rendered with color conversion enabled, so
    // toggling `apply_color_conversion` forces a full-frame render.
    bool last_apply_color_conversion = false;
  };

  struct PendingSemaphoreWait {
    PendingSemaphoreWait(zx::event fence_in, std::vector<escher::SemaphorePtr> semaphores_in)
        : fence(std::move(fence_in)),
          semaphores(std::move(semaphores_in)),
          wait(fence.get(), ZX_EVENT_SIGNALED) {}

    zx::event fence;
    std::vector<escher::SemaphorePtr> semaphores;
    // Declared last so `wait` is canceled before `semaphores` and `fence` are destroyed.
    async::WaitOnce wait;
  };

  std::pmr::unordered_map<GlobalImageId, RenderTarget> render_target_map_;
  std::pmr::unordered_map<GlobalImageId, escher::ImagePtr> readback_image_map_;

  // 1x1 white texture used on the main thread for solid-color layers and
  // protected-content replacement.
  escher::TexturePtr white_texture_;

  std::unique_ptr<escher::DebugFont> debug_font_;

  uint32_t frame_number_ = 0;
  bool disable_lazy_pipeline_creation_ = false;
  // Defaults to `is_virtual_gpu_`; kept separate and mutable (main-thread-only) so tests can
  // exercise the keepalive path on non-virtual GPUs.
  bool keep_release_semaphores_alive_;

  const async_dispatcher_t* const main_dispatcher_;

  uint32_t layout_transitions_for_testing_ = 0;
  std::optional<vk::ImageLayout> last_acquire_old_layout_for_testing_;
  bool fail_unprotected_transition_submit_for_testing_ = false;

  // Main-thread-only revocation token for sysmem constraints oplocks (lazily initialized on first
  // `CreateGpuCollection()` opt-in; closed on `~VkRenderer()`).
  OplockParticipant oplock_participant_;

  // `std::pmr::list` preserves stable addresses for registered `async::WaitOnce` instances and O(1)
  // self-erasure on virtual GPUs.
  std::pmr::list<PendingSemaphoreWait> pending_semaphore_waits_;
};

}  // namespace flatland

#endif  // SRC_UI_SCENIC_LIB_FLATLAND_RENDERER_VK_RENDERER_H_
