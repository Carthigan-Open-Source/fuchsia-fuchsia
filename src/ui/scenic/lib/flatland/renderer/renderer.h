// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_FLATLAND_RENDERER_RENDERER_H_
#define SRC_UI_SCENIC_LIB_FLATLAND_RENDERER_RENDERER_H_

#include <fidl/fuchsia.images2/cpp/fidl.h>
#include <fidl/fuchsia.math/cpp/fidl.h>
#include <fidl/fuchsia.sysmem2/cpp/wire.h>
#include <lib/fit/result.h>
#include <lib/fpromise/promise.h>
#include <lib/zx/event.h>

#include <memory>
#include <optional>
#include <span>

#include "src/ui/lib/escher/geometry/types.h"
#include "src/ui/scenic/lib/allocation/buffer_collection_importer.h"
#include "src/ui/scenic/lib/allocation/id.h"
#include "src/ui/scenic/lib/allocation/image_metadata.h"
#include "src/ui/scenic/lib/flatland/flatland_types.h"
#include "src/ui/scenic/lib/flatland/image_import/image_importer.h"
#include "src/ui/scenic/lib/flatland/image_import/imported_collection.h"
#include "src/ui/scenic/lib/flatland/image_import/imported_image.h"
#include "src/ui/scenic/lib/flatland/renderer/omitted_layer_tracker.h"

#include <glm/glm.hpp>
#include <glm/mat3x3.hpp>
#include <glm/vec2.hpp>
#include <glm/vec4.hpp>

namespace flatland {

// Typedef to a flatland type.
using Rectangle2D = escher::Rectangle2D;

// This is the main renderer interface used by the Flatland System. Since Flatland is
// agnostic to the implementation of the renderer, it is declared here as a virtual
// interface, whose concrete implementation is to be injected into Flatland.
//
// `ImportBufferCollection()`, `ReleaseBufferCollection()`, and `ImportBufferImage()` accept only
// `kRenderTarget` and `kReadback`; `kClientImage` aborts via `FX_CHECK` and is imported through
// `CreateGpuCollection()` / `CreateGpuImage()` via `ImageImporterImpl`
// (image_import/DESIGN.md#renderer-contract).
class Renderer {
 public:
  using GpuImage = ImportedImage::GpuImage;
  using GpuCollection = ImportedCollection::GpuCollection;

  virtual ~Renderer() = default;

  // Main thread only. Binds `token` to a renderer buffer collection and sets
  // client-image constraints; destroying the returned slot on the main thread
  // destroys the underlying collection (image_import/DESIGN.md#renderer-contract).
  // Returns `ImportImageError::kCollectionFailed` when `collection_id` is
  // invalid, `token` is invalid, or binding or constraint setting fails.
  virtual fit::result<ImportImageError, std::unique_ptr<GpuCollection>> CreateGpuCollection(
      allocation::GlobalBufferCollectionId collection_id,
      fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token) = 0;

  // Safe from any thread. Creates and memory-binds a client GPU image without
  // touching main-thread Escher state. `per_buffer_bytes` is Sysmem's
  // `buffer_settings.raw_vmo_size` (which equals `zx_vmo_get_size()` and includes
  // driver `pad_*` padding such as Lavapipe's block padding), not `size_bytes`.
  // On non-virtual GPUs, `CreateGpuImage()` rejects
  // `vkGetImageMemoryRequirements().size > per_buffer_bytes` with
  // `kImageTooLarge` before calling `vkAllocateMemory()`.
  //
  // Preconditions: `collection` must come from this `Renderer`, sysmem
  // allocation for `collection` must be complete, `metadata.collection_id` must
  // equal `collection`'s ID when `metadata.collection_id != allocation::kInvalidId`,
  // and `collection` must outlive the `CreateGpuImage()` call (the returned
  // `GpuImage` does not reference `collection` after the call; the importer
  // keeps `collection` alive while any of its images is live
  // (image_import/DESIGN.md#ownership)). Destroying a returned slot with
  // `WasSampled() == true` runs on the main thread only, while a slot with
  // `WasSampled() == false` may be destroyed on any thread
  // (image_import/DESIGN.md#renderer-contract).
  //
  // Failure codes: `kInvalidVmoIndex` when `metadata.vmo_index` is out of
  // bounds, `kImageTooLarge` when `per_buffer_bytes == 0` or
  // `memory_requirements.size > per_buffer_bytes` (checked before
  // `vkAllocateMemory()` on non-virtual GPUs), and `kGpuImportFailed` for
  // invalid metadata or any other Vulkan or driver import failure.
  virtual fit::result<ImportImageError, std::unique_ptr<GpuImage>> CreateGpuImage(
      const allocation::ImageMetadata& metadata, GpuCollection& collection,
      uint64_t per_buffer_bytes) = 0;

  // Main thread only. Registers a render-target or readback buffer collection (`usage` must be
  // `kRenderTarget` or `kReadback`) and sets this renderer's constraints on `token`. Passing
  // `kClientImage` aborts; client collections are registered through `CreateGpuCollection()`
  // instead.
  //
  // Preconditions: `collection_id != allocation::kInvalidId`, `token` is valid, and sysmem
  // allocation for `token` has not completed yet. The returned promise may complete asynchronously,
  // and `*this` and `sysmem_allocator` must outlive it. `size`, when set, constrains the image
  // dimensions on `token`.
  //
  // Registrations are keyed by `(collection_id, usage)`. The promise resolves to an error if that
  // pair is already registered. Destroying the returned promise before the renderer resolves it
  // cancels the import so no registration is left behind; callers dropping a promise that may have
  // already resolved `ok()` must poll it and call `ReleaseBufferCollection()` if it succeeded.
  // Callers may poll the promise with a custom `fpromise::context` that is not an `async::Context`,
  // whose `executor()` may be `nullptr`, and whose `suspend_task()` may return empty (used for
  // synchronous cancellation checks and abandonment tracking), so implementations must not call
  // `context.executor()` or `context.as<async::Context>()`.
  virtual fpromise::promise<> ImportBufferCollection(
      allocation::GlobalBufferCollectionId collection_id,
      fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
      fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token,
      allocation::BufferCollectionUsage usage, std::optional<fuchsia_math::SizeU> size) = 0;

  // Main thread only. Releases a render-target or readback buffer collection (`usage` must be
  // `kRenderTarget` or `kReadback`). Passing `kClientImage` aborts. A no-op if
  // `(collection_id, usage)` is not registered. May be called while images imported from the
  // collection are still live.
  virtual void ReleaseBufferCollection(allocation::GlobalBufferCollectionId collection_id,
                                       allocation::BufferCollectionUsage usage) = 0;

  // Main thread only. Imports a render-target or readback image (`kRenderTarget` or `kReadback`)
  // from a registered buffer collection. Passing `kClientImage` aborts; client images are imported
  // through `CreateGpuImage()` instead. Sysmem allocation for `metadata.collection_id` must already
  // be complete; the returned promise is already resolved and returns an error if allocation is
  // incomplete, if `metadata` violates the collection's negotiated Sysmem `ImageFormatConstraints`
  // or `buffer_settings.size_bytes`, or (on non-virtual GPUs) if
  // `vkGetImageMemoryRequirements().size > raw_vmo_size`.
  virtual fpromise::promise<> ImportBufferImage(const allocation::ImageMetadata& metadata,
                                                allocation::BufferCollectionUsage usage) = 0;

  // Main thread only. Releases a render-target image and any readback image imported with the same
  // ID. `image_id` must not be `kInvalidImageId`; releasing any other ID that was never imported or
  // has already been released is a no-op.
  virtual void ReleaseBufferImage(allocation::GlobalImageId image_id) = 0;

  // Optional arguments passed to Renderer::Render().
  struct RenderArgs {
    // Fences that will be signaled once rendering has completed. Each fence must be a valid
    // `zx::event` with `ZX_DEFAULT_EVENT_RIGHTS` (invalid or rights-attenuated fences are logged
    // and skipped by `VkRenderer`). Each fence must not be pending from an earlier render, and no
    // other holder with `ZX_RIGHT_SIGNAL` may signal or clear it until rendering completes; callers
    // accepting untrusted events must pass a private fence and forward completion.
    // `ZX_EVENT_SIGNALED` is cleared before submission, and callers may close their fence handles
    // immediately after `Render()` returns.
    std::span<zx::event> release_fences;

    // If true, instructs the renderer to apply color conversion using the values specified by
    // |SetColorConversionValues|.
    bool apply_color_conversion = false;

    // If present, the renderer should render the frame number above the other content.
    std::optional<uint64_t> display_frame_number;

    // When non-null, `Render()` increments per-reason counts for scene-graph
    // layers skipped due to import failure (such as a GPU `kFailed` image);
    // layers skipped because `released` is set or `kReleased` are not counted.
    OmittedLayerTracker::ReasonCounts* omitted_layer_counts = nullptr;

    // Screen-space damage rectangles (in render-target pixel coordinates) specifying the regions
    // that must be re-rendered. An empty span means the entire render target is damaged.
    //
    // Caller invariants:
    // - Per-target buffer-age accumulation: rects must cover all changes since the last `Render()`
    //   into this specific `render_target` (for multi-buffered swapchains, the union of damage
    //   over the buffer's age).
    // - Full-target invalidation: pass an empty span whenever external writes invalidate
    //   `render_target`.
    // - Lower-bound hint and full-scene `layers`: `damage_rects` is a lower-bound hint.
    //   Implementations may expand rects for tile alignment, coalesce them, or fall back to a
    //   full-frame render (such as on the target's first render, when `display_frame_number` is
    //   set, when all rects are empty or offscreen, or when aligned damage exceeds 70% of the
    //   framebuffer), so `layers` must always describe the complete scene rather than pre-culled
    //   layers.
    std::span<const types::Rectangle> damage_rects;
  };

  // Renders `layers` into `render_target`. Main thread only. Behavior may differ across subclass
  // implementations, including `NullRenderer`.
  //
  // `render_args` contains optional arguments that affect rendering; see `struct RenderArgs`.
  //
  // If any image layer in `layers` uses protected memory while `render_target` does not, the
  // renderer replaces the protected content with solid black.
  //
  // Every `ResolvedLayer::ImageContent::image` must be non-null and must already have
  // `released` set, or GPU state `kReady`, `kFailed`, or `kReleased`
  // (`EngineImageImporter::PrepareForGpuComposition()` must run first), and any
  // `kReady` `ImportedImage` in `layers` must hold a `GpuImage` created by this
  // `Renderer`.
  virtual void Render(const allocation::ImageMetadata& render_target,
                      std::span<const ResolvedLayer> layers, const RenderArgs& render_args) = 0;

  // Values needed to adjust the color of the framebuffer as a postprocessing effect.
  virtual void SetColorConversionValues(const fidl::Array<float, 9>& coefficients,
                                        const fidl::Array<float, 3>& preoffsets,
                                        const fidl::Array<float, 3>& postoffsets) = 0;

  // Returns the pixel format that the renderer prefers to use for render targets.
  // TODO(https://fxbug.dev/42065293): Rename this to reflect that it's for a render target.
  virtual fuchsia_images2::PixelFormat ChoosePreferredRenderTargetFormat(
      const std::vector<fuchsia_images2::PixelFormat>& available_formats) const = 0;

  // Returns true if the renderer is capable of switching to protected mode.
  virtual bool SupportsRenderInProtected() const = 0;

  // Returns true if the renderer has to switch to protected mode to render the given |images|. If
  // true, the caller is responsible for providing a render target using the protected memory when
  // calling Render(). Every `ResolvedLayer::ImageContent::image` must be non-null and must
  // already have `released` set, or GPU state `kReady`, `kFailed`, or
  // `kReleased` (`EngineImageImporter::PrepareForGpuComposition()` must run
  // first), and any `kReady` `ImportedImage` in `layers` must hold a `GpuImage`
  // created by this `Renderer`.
  // TODO(https://fxbug.dev/42062402): The caller should be able to figure out if the images are
  // protected. Remove this after moving to prunable tokens in the callers.
  virtual bool RequiresRenderInProtected(std::span<const ResolvedLayer> layers) const = 0;

  // Implementations which use Vulkan or similar should implement this by generating render passes
  // and pipelines, so that there is no jank due to lazily generating them later.
  virtual void WarmPipelineCache() {}
};

}  // namespace flatland

#endif  // SRC_UI_SCENIC_LIB_FLATLAND_RENDERER_RENDERER_H_
