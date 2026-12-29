// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_FLATLAND_ENGINE_DISPLAY_COMPOSITOR_H_
#define SRC_UI_SCENIC_LIB_FLATLAND_ENGINE_DISPLAY_COMPOSITOR_H_

#include <fidl/fuchsia.hardware.display.types/cpp/fidl.h>
#include <fidl/fuchsia.hardware.display/cpp/fidl.h>
#include <fidl/fuchsia.sysmem2/cpp/fidl.h>
#include <lib/async/dispatcher.h>
#include <lib/zx/time.h>

#include <cstdint>
#include <deque>
#include <memory>
#include <optional>
#include <span>
#include <unordered_map>
#include <vector>

#include "src/ui/scenic/lib/display/coordinator_proxy/coordinator_proxy.h"
#include "src/ui/scenic/lib/display/display.h"
#include "src/ui/scenic/lib/display/fidl_id_types.h"
#include "src/ui/scenic/lib/flatland/engine/color_conversion_state_machine.h"
#include "src/ui/scenic/lib/flatland/engine/display_damage_tracker.h"
#include "src/ui/scenic/lib/flatland/engine/engine_types.h"
#include "src/ui/scenic/lib/flatland/engine/release_fence_manager.h"
#include "src/ui/scenic/lib/flatland/image_import/engine_image_importer.h"
#include "src/ui/scenic/lib/flatland/renderer/omitted_layer_tracker.h"
#include "src/ui/scenic/lib/flatland/renderer/renderer.h"
#include "src/ui/scenic/lib/scheduling/vsync_timing.h"

namespace flatland {

namespace test {
class DisplayCompositorSmokeTest;
class DisplayCompositorPixelTest;
class DisplayCompositorTest;
}  // namespace test

// Provides overridable default values for constructing a `DisplayCompositor`.
struct DisplayCompositorConfig {
  // If true, all images will be tinted when we fall back to GPU-compositing.
  bool tint_gpu_fallback_images = false;

  // If true, the current frame number will be displayed above all other images.
  bool enable_frame_counter_overlay = false;
};

// Composites Flatland render data onto displays either by direct hardware scanout via
// `CoordinatorProxy` or by GPU composition via `Renderer`, coordinating client image readiness
// with `EngineImageImporter` on the main thread (image_import/DESIGN.md#frame).
class DisplayCompositor final : public std::enable_shared_from_this<DisplayCompositor> {
 public:
  // Describes the result of `RenderFrame()`. If it succeeds it is either by showing client images
  // directly on the display, or by first using the GPU to composite them into a single image.
  enum class RenderFrameResult { kDirectToDisplay, kGpuComposition, kFailure };

  // Args which can be passed to customize `RenderFrame()` behavior in tests. The default values
  // are the ones used in production.
  struct RenderFrameTestArgs {
    bool force_gpu_composition = false;

    // Allows `RenderFrame()` to provide a default value while keeping aggregate initialization.
    static RenderFrameTestArgs Default() { return {}; }
  };

  // All pointer/smart-pointer arguments (`main_dispatcher`, `coordinator_proxy`, `renderer`,
  // `image_importer`) must be non-null and `sysmem_allocator` must be valid (`FX_CHECK`ed).
  DisplayCompositor(async_dispatcher_t* main_dispatcher,
                    std::shared_ptr<display::CoordinatorProxy> coordinator_proxy,
                    const std::shared_ptr<Renderer>& renderer,
                    fidl::WireClient<fuchsia_sysmem2::Allocator> sysmem_allocator,
                    std::shared_ptr<EngineImageImporter> image_importer,
                    const DisplayCompositorConfig& config);

  ~DisplayCompositor();

  // Generates a frame and presents it to the display via the 5-step direct-to-display sequence or
  // GPU composition fallback (image_import/DESIGN.md#frame). Every entry in `render_data_list`
  // must have a unique `display_id`. Only called from the main thread.
  RenderFrameResult RenderFrame(uint64_t frame_number, zx::time presentation_time,
                                std::span<const RenderData> render_data_list,
                                std::vector<zx::event> release_fences,
                                std::vector<zx::counter> release_counters,
                                std::vector<zx::counter> present_fences,
                                scheduling::FramePresentedCallback callback,
                                RenderFrameTestArgs test_args = RenderFrameTestArgs::Default());

  // Notifies the compositor and `ReleaseFenceManager` that a frame was skipped without rendering.
  // `frame_number` must exceed every frame number previously passed to `RenderFrame()` or
  // `SkipFrame()`. Only called from the main thread.
  void SkipFrame(uint64_t frame_number, std::vector<zx::event> release_fences,
                 std::vector<zx::counter> release_counters, std::vector<zx::counter> present_fences,
                 scheduling::FramePresentedCallback callback);

  // Register a new display to the `DisplayCompositor`, which also generates the render targets to
  // be presented on the display when compositing on the GPU. If `num_render_targets` is 0, this
  // function will not create any render targets for GPU composition for that display. The buffer
  // collection info is also returned back to the caller via an output parameter when
  // `out_collection_info` is provided.
  // TODO(https://fxbug.dev/42137737): We need to figure out exactly how we want the display to
  // anchor to the Flatland hierarchy. Only called from the main thread.
  fpromise::promise<> AddDisplay(
      display::Display* display, DisplayInfo info, uint32_t num_render_targets,
      fuchsia_sysmem2::BufferCollectionInfo* out_collection_info = nullptr);

  // Unregisters a disconnected display, releasing its coordinator layers, wait events, render
  // target collections/images, vsync callback, and pending config references.
  //
  // Preconditions:
  // - Must be called from the main thread.
  // - Callers must invoke this only after the display has disconnected (via
  //   `CoordinatorListener/OnDisplaysChanged()`); calling `DestroyLayer()` on a still-connected
  //   display closes the coordinator channel with `ZX_ERR_BAD_STATE`.
  // - Unknown `display_id` values are treated as a no-op.
  void RemoveDisplay(display::DisplayId display_id);

  // Values needed to adjust the color of the framebuffer as a postprocessing effect.
  // Only called from the main thread.
  void SetColorConversionValues(const fidl::Array<float, 9>& coefficients,
                                const fidl::Array<float, 3>& preoffsets,
                                const fidl::Array<float, 3>& postoffsets);

  // Clamps the minimum value for all channels on all pixels on the display to this number.
  // Only called from the main thread.
  bool SetMinimumRgb(uint8_t minimum_rgb);

  // Sets the power mode of `display_id`, synchronously. Returns `ZX_OK`, or one of the
  // errors of `fuchsia.ui.display.singleton/DisplayPower`:
  // - `ZX_ERR_NOT_FOUND` if this compositor or the coordinator does not have the display
  // - `ZX_ERR_NOT_SUPPORTED` if the driver or hardware cannot do `mode`
  // - `ZX_ERR_INTERNAL` for any other failure.
  //
  // On `kOff`, frames applied to `display_id` before this call will never be acknowledged by a
  // config latch from `display_id`, so `display_id` is retired from pending configs (signaling
  // fences once no other display still depends on those frames) and a solid black config is
  // committed for `display_id`. If all displays are dark, all remaining frames in
  // `ReleaseFenceManager` are marked presented immediately.
  //
  // Only called from the main thread.
  zx_status_t SetDisplayPowerMode(display::DisplayId display_id,
                                  fuchsia_hardware_display_types::PowerMode mode);

  // False for a display this compositor does not have. Only called from the main thread.
  bool IsDisplayDark(display::DisplayId display_id) const;

  // Drops layers whose image was released by `ReleaseImageImmediately2()` and ensures remaining
  // client images reach a terminal GPU import state (`kReady`, `kFailed`, or `kReleased`) before
  // `Engine::PrepareRenderablesForGpuComposition()` hands `layers` to screen capture. Failed images
  // stay in `layers` for the renderer to skip. Main thread only; every
  // `ResolvedLayer::ImageContent::image` in `layers` must be non-null (`FX_CHECK`ed).
  void PrepareLayersForGpuComposition(std::vector<ResolvedLayer>& layers);

  // Only called from the main thread; the returned reference is accessed on the main thread only.
  const OmittedLayerTracker& omitted_layer_tracker() const { return omitted_layer_tracker_; }

  display::CoordinatorProxy* GetDisplayCoordinatorForTest() { return &display_coordinator_; }

 private:
  friend class test::DisplayCompositorSmokeTest;
  friend class test::DisplayCompositorPixelTest;
  friend class test::DisplayCompositorTest;

  struct FrameEventData {
    display::EventId wait_id;
    zx::event wait_event;
  };

  struct AllocatedRenderTargets {
    std::vector<allocation::ImageMetadata> targets;
    uint32_t tiling_type = fuchsia_hardware_display_types::kImageTilingTypeLinear;
  };

  struct DisplayEngineData {
    // The maximum number of hardware layers supported by this display.
    uint32_t max_layer_count = 0;

    // Vsync timing shared with `display::Display`, read when reporting `vsync_interval` to
    // `EngineImageImporter::OnFrameCommitted()`.
    std::shared_ptr<const scheduling::VsyncTiming> vsync_timing;

    // The layer used to render an empty scene to the display through a solid black color.
    display::LayerId empty_scene_layer;

    // The display area, which `empty_scene_layer` fills.
    display::Rectangle empty_scene_destination;

    // The hardware layers created upfront for this display.
    std::vector<display::LayerId> layers;

    // Number of render targets per swapchain (`render_targets` and `protected_render_targets`).
    uint32_t vmo_count = 0;

    // Next swapchain index to render into during GPU composition.
    uint32_t curr_vmo = 0;

    // Render targets and tiling type for non-protected GPU composition.
    std::vector<allocation::ImageMetadata> render_targets;
    uint32_t render_target_tiling_type = fuchsia_hardware_display_types::kImageTilingTypeLinear;

    // Render targets and tiling type for protected GPU composition.
    std::vector<allocation::ImageMetadata> protected_render_targets;
    uint32_t protected_render_target_tiling_type =
        fuchsia_hardware_display_types::kImageTilingTypeLinear;

    // Synchronizes GPU rendering completion with display scanout.
    std::vector<FrameEventData> frame_event_datas;

    // Display mode to apply on the next committed configuration.
    std::optional<display::WireDisplayMode> updated_display_mode;

    // True after `SetDisplayPowerMode(kOff)` succeeded for this display, until another mode
    // succeeds. While true, a config latch for an unknown config stamp is expected (see
    // `OnConfigLatched()`).
    bool is_dark = false;

    // The latest `ConfigStamp` acknowledged by a VSync for this display.
    std::optional<display::WireConfigStamp> last_presented_config_stamp;

    // Registered `Display::AddConfigLatchedCallback()` handle and weak pointer to the display so
    // `RemoveDisplay()` can unregister cleanly without risking UAF if the `Display` was already
    // destroyed.
    fxl::WeakPtr<display::Display> display;
    std::optional<display::Display::CallbackId> config_latched_callback_id;

    // True when this display currently holds client direct-scanout image buffers on screen.
    bool has_direct_scanout_content = false;

    // Per-display hardware color conversion state machine.
    ColorConversionStateMachine cc_state_machine;

    // Monotonic generation stamped on `AddDisplay()` so late-completing render-target allocations
    // from a removed display are released even if the same `DisplayId` is re-added.
    uint64_t add_generation = 0;

    // Tracks frame-to-frame layer diffs and per-render-target accumulated damage for partial GPU
    // composition.
    DisplayDamageTracker damage_tracker;
  };

  struct DirectToDisplayResult {
    FrameOutcome outcome;
    display::WireConfigStamp config_stamp{fuchsia_hardware_display::wire::kInvalidConfigStampValue};
  };

  // Called when `latched_config_stamp` becomes latched on `display_id`, retiring every earlier
  // applied config. Notifies `release_fence_manager_.OnDisplayConfigLatched()` for the latched and
  // superseded pending frames (fence-signaling timing is governed by `ReleaseFenceManager`).
  void OnConfigLatched(display::DisplayId display_id, zx::time_monotonic timestamp,
                       display::WireConfigStamp latched_config_stamp);

  fpromise::promise<AllocatedRenderTargets> AllocateDisplayRenderTargets(
      bool use_protected_memory, uint32_t num_render_targets, const fuchsia_math::SizeU& size,
      fuchsia_images2::PixelFormat pixel_format,
      fuchsia_sysmem2::BufferCollectionInfo* out_collection_info = nullptr);

  fpromise::promise<> ImportRenderTargetImage(const allocation::ImageMetadata& metadata,
                                              uint32_t tiling_type);

  FrameEventData NewFrameEventData();

  std::optional<display::WireConfigStamp> PerformGpuComposition(
      uint64_t frame_number, uint64_t trace_flow_id, zx::time presentation_time,
      std::span<const RenderData> render_data_list, std::vector<zx::event> release_fences,
      std::vector<zx::counter> release_counters, std::vector<zx::counter> present_fences,
      scheduling::FramePresentedCallback callback,
      OmittedLayerTracker::ReasonCounts* out_omitted_counts);

  DirectToDisplayResult TryDirectToDisplay(std::span<const RenderData> render_data_list,
                                           std::span<ImportedImage* const> unique_images,
                                           uint64_t frame_number, uint64_t trace_flow_id);

  void SetDisplayLayers(display::DisplayId display_id, std::span<const display::LayerId> layers);

  void SetEmptySceneDisplayLayers(display::DisplayId display_id, DisplayEngineData& data);

  void ApplyLayerColor(const display::LayerId& layer_id, const SrcToDest& geometry,
                       const std::array<float, 4>& color, const types::BlendMode& blend_mode);

  // Stages primary-layer layout state (`SetLayerPrimaryConfig()`, `SetLayerPrimaryPosition()`, and
  // `SetLayerPrimaryAlpha()`) without setting an image so `ValidateDraftLayout()` can check the
  // layout before display imports complete.
  void StageLayerPrimaryLayout(const display::LayerId& layer_id, const ResolvedLayer& layer,
                               uint32_t tiling_type);

  // Stages primary-layer layout state and binds the layer's image and wait event.
  void ApplyLayerImage(const display::LayerId& layer_id, const ResolvedLayer& layer,
                       uint32_t tiling_type, const display::EventId& wait_id);

  display::WireConfigStamp NextConfigStamp();
  void RecordPendingConfig(display::WireConfigStamp config_stamp, uint64_t frame_number,
                           uint64_t trace_flow_id,
                           std::vector<display::DisplayId> rendered_displays);
  void RetirePendingConfigsForDisplay(display::DisplayId display_id, zx::time_monotonic timestamp,
                                      std::optional<display::WireConfigStamp> up_to_stamp);

  zx::result<display::WireConfigStamp> ApplyConfig(
      uint64_t frame_number, uint64_t trace_flow_id,
      std::vector<display::DisplayId> rendered_displays);

  bool ImportBufferCollectionToDisplayCoordinator(
      allocation::GlobalBufferCollectionId identifier,
      fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token,
      const fuchsia_hardware_display_types::wire::ImageBufferUsage& image_buffer_usage);

  // Works around inconvenient `fuchsia.hardware.display.Coordinator` APIs. We can't set the
  // display mode immediately when notified of a new display, because the API doesn't allow a
  // display config with no layers. So we stash it and apply it the next time we have a config
  // to apply.
  bool MaybeSetPendingDisplayMode(const display::DisplayId& display_id);
  void ClearAllPendingDisplayModes(std::span<const RenderData> render_data_list);

  void ReleaseRenderTargets(const std::vector<allocation::ImageMetadata>& targets);

  // References the coordinator to keep it alive. Use `display_coordinator_` instead.
  std::shared_ptr<display::CoordinatorProxy> display_coordinator_shared_ptr_;

  // Main-thread proxy to `fuchsia.hardware.display/Coordinator`.
  display::CoordinatorProxy& display_coordinator_;

  const std::shared_ptr<Renderer> renderer_;
  const std::shared_ptr<EngineImageImporter> image_importer_;

  std::unordered_map<display::DisplayId, DisplayEngineData> display_engine_data_map_;
  ReleaseFenceManager release_fence_manager_;
  OmittedLayerTracker omitted_layer_tracker_;

  // Stores information about a committed display configuration.
  struct ApplyConfigInfo {
    display::WireConfigStamp config_stamp;
    uint64_t frame_number;
    uint64_t trace_flow_id;
    // Displays included in this committed config that have not yet acknowledged it.
    std::vector<display::DisplayId> remaining_displays;
  };

  // The next `ConfigStamp` value used in an `ApplyConfig()` or `CommitValidatedConfig()` call.
  display::WireConfigStamp next_config_stamp_{1};

  // The highest `ConfigStamp` successfully committed to the display coordinator by this
  // compositor.
  display::WireConfigStamp last_committed_config_stamp_{
      fuchsia_hardware_display::wire::kInvalidConfigStampValue};

  // A queue storing all display frame configurations that are applied but not yet shown on all
  // target display devices.
  std::deque<ApplyConfigInfo> pending_apply_configs_;

  // The last frame number passed to `RenderFrame()` or `SkipFrame()`, used to assert that the
  // frame number is strictly increasing.
  std::optional<uint64_t> last_frame_number_;

  fidl::WireClient<fuchsia_sysmem2::Allocator> sysmem_allocator_;
  std::optional<ColorConversionData> color_conversion_data_;
  // Incremented in `SetColorConversionValues()` so `DisplayDamageTracker` invalidates cached
  // render targets when color-conversion coefficients change while GPU color conversion stays on.
  uint64_t color_conversion_version_ = 0;
  uint64_t next_display_add_generation_ = 1;
  async_dispatcher_t* const main_dispatcher_;
  const DisplayCompositorConfig config_;
};

}  // namespace flatland

#endif  // SRC_UI_SCENIC_LIB_FLATLAND_ENGINE_DISPLAY_COMPOSITOR_H_
