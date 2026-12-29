// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_FLATLAND_ENGINE_ENGINE_H_
#define SRC_UI_SCENIC_LIB_FLATLAND_ENGINE_ENGINE_H_

#include <fidl/fuchsia.ui.display.color/cpp/fidl.h>
#include <lib/fit/function.h>
#include <lib/inspect/component/cpp/component.h>
#include <lib/zx/eventpair.h>

#include <map>
#include <memory_resource>
#include <optional>
#include <span>
#include <string>
#include <utility>
#include <vector>

#include "src/ui/scenic/lib/display/fidl_id_types.h"
#include "src/ui/scenic/lib/flatland/engine/display_compositor.h"
#include "src/ui/scenic/lib/flatland/flatland_display.h"
#include "src/ui/scenic/lib/flatland/flatland_presenter_impl.h"
#include "src/ui/scenic/lib/flatland/flatland_types.h"
#include "src/ui/scenic/lib/flatland/global_matrix_data.h"
#include "src/ui/scenic/lib/flatland/global_resolved_layers.h"
#include "src/ui/scenic/lib/flatland/link_system.h"
#include "src/ui/scenic/lib/flatland/uber_struct_system.h"
#include "src/ui/scenic/lib/scheduling/frame_scheduler.h"
#include "src/ui/scenic/lib/view_tree/snapshot_types.h"

namespace flatland {

using GetRootTransformFunc = fit::function<std::optional<TransformHandle>()>;
using Renderables = std::vector<ResolvedLayer>;

// Engine is responsible for building a display list for DisplayCompositor, to insulate it from
// needing to know anything about the Flatland scene graph.
class Engine {
 public:
  // Holds the cached global transform state generated from each Flatland session's `UberStruct`
  // and linked together by the `LinkSystem`. Recomputed only when a transform-level change is made
  // in the global scene graph (`needs_full_rebuild == true`). Public for testing.
  struct SceneState {
    explicit SceneState(std::pmr::memory_resource* resource = std::pmr::get_default_resource())
        : links(resource) {}

    // Empties every field without deallocating memory, and sets `cleared`.
    void Clear();

    UberStructSnapshot snapshot;
    GlobalTopologyData::LinkTopologyMap links;
    // The `LinkSystem` generation that `links` was copied at (`0` on construction and after
    // `Clear()`). `RenderScheduledFrame()` and `GenerateViewTreeSnapshot()` compare against this
    // value to detect a link-topology change.
    uint64_t link_topology_generation = 0;
    flatland::GlobalTopologyData topology_data;
    flatland::GlobalMatrixVector global_matrices;
    flatland::GlobalTransformClipRegionVector clip_regions;
    flatland::GlobalOpacityVector opacities;
    std::vector<ResolvedLayerStack> resolved_layer_stacks;
    // Number of times the state was rebuilt by `PrepareSceneState()`,
    // rather than reusing the existing state.  Used by tests to distinguish
    // a frame that reused the cached state from one that rebuilt it.
    uint64_t rebuild_count = 0;
    // True while this object describes no frame: on construction and after `Clear()`. The rebuild
    // arm of `PrepareSceneState()` resets it. Reusing a cleared state is a caller error.
    bool cleared = true;
  };

  // Maintains `scene_state` for a frame.  Every frame, `snapshot`, `links`, and
  // `link_topology_generation` are moved into `scene_state`; `links` is `std::nullopt` when the
  // cached links are still current.  When `needs_full_rebuild` is true, the global transform state
  // is rebuilt; otherwise it is reused (debug builds use `FindStaleSceneStateInput()` to verify
  // that it's safe to reuse).
  static void PrepareSceneState(SceneState& scene_state, UberStructSnapshot snapshot,
                                std::optional<GlobalTopologyData::LinkTopologyMap> links,
                                uint64_t link_topology_generation,
                                TransformHandle::InstanceId link_system_id,
                                TransformHandle root_transform, bool needs_full_rebuild);

  // Returns a description of the first input of the cached global transform state in
  // `scene_state` that differs in the new frame's `snapshot`, `links`, or `root_transform`, or
  // `std::nullopt` if reusing that state for the new frame is valid.
  //
  // This is the only runtime check that reuse is correct.  A mutator that forgets its change
  // signal leaves the cached state stale, which in production shows up as stale rendering, hit
  // testing, and layout, with no error.  `PrepareSceneState()` runs it only in debug builds,
  // because it scans every session's transform inputs; it is a function so that tests can
  // exercise it in every build type.  When the transform stage gains an input, compare it here.
  static std::optional<std::string> FindStaleSceneStateInput(
      const SceneState& scene_state, const UberStructSnapshot& snapshot,
      const GlobalTopologyData::LinkTopologyMap& links, TransformHandle root_transform);

  Engine(std::shared_ptr<flatland::DisplayCompositor> flatland_compositor,
         std::shared_ptr<flatland::FlatlandPresenterImpl> flatland_presenter,
         std::shared_ptr<flatland::UberStructSystem> uber_struct_system,
         std::shared_ptr<flatland::LinkSystem> link_system, inspect::Node inspect_node,
         GetRootTransformFunc get_root_transform);
  ~Engine() = default;

  // Orchestrates the generation and submission of a frame to the `DisplayCompositor`.
  //
  // This updates scene topology and link watchers, culls invisible content, and
  // handles first-frame startup logic to avoid driving the display before content
  // is ready.
  //
  // When `display` is null because no FlatlandDisplay exists, clears `scene_state_` and skips the
  // frame so that `LinkSystem::UpdateLinkWatchers()` (and any direct `GenerateViewTreeSnapshot()`
  // call in tests; in production `App` emits an empty ViewTree snapshot directly when there is no
  // display) observes an empty scene instead of the last rendered one.
  void RenderScheduledFrame(uint64_t frame_number, zx::time presentation_time,
                            const FlatlandDisplay* display,
                            scheduling::FramePresentedCallback callback);

  // Multi-display overload rendering all non-dark attached `displays` in a single frame.
  void RenderScheduledFrame(uint64_t frame_number, zx::time presentation_time,
                            std::span<const FlatlandDisplay* const> displays,
                            scheduling::FramePresentedCallback callback);

  // Dispatches updated layout information (coordinate transforms, view dimensions,
  // device pixel ratio, etc.) to layout observers and link watchers based on the
  // current frame's scene state.
  //
  // CRITICAL: This must be called *after* the new ViewTree snapshot has been fully
  // updated and published (e.g. in `UpdateSnapshot()`). This ensures layout observers
  // do not query or receive layout updates against a stale ViewTree snapshot.
  void UpdateLinkWatchersAfterViewTreePublished();

  // Snapshots the current Flatland content tree from the cached `scene_state_` prepared during
  // `RenderScheduledFrame()`. `root_transform` is set from the root transform of the display
  // returned from `FlatlandManager::GetPrimaryFlatlandDisplayForRendering`, and is checked
  // against the root of `scene_state_`'s global topology when non-empty.
  view_tree::GeneratedSubtreeSnapshot GenerateViewTreeSnapshot(
      const TransformHandle& root_transform);

  // Multi-display overload: returns a single SubtreeSnapshot covering all `displays`. When only
  // one display has content, returns its SubtreeSnapshot directly; when multiple displays have
  // disjoint roots, attaches them under a synthetic forest root ViewNode so ViewTreeSnapshotter
  // preserves a single connected tree.
  view_tree::GeneratedSubtreeSnapshot GenerateViewTreeSnapshot(
      std::span<const std::shared_ptr<FlatlandDisplay>> displays);

  // Checks whether any unculled, non-released layer exists on the display without realizing GPU
  // imports or invoking `DisplayCompositor::PrepareLayersForGpuComposition()`. Main thread only;
  // every `ResolvedLayer::ImageContent::image` in the resolved layers must be non-null
  // (src/ui/scenic/lib/flatland/image_import/DESIGN.md#frame).
  bool HasRenderables(const FlatlandDisplay& display);

  // Returns all renderables reachable from the display's root transform, dropping any layers
  // whose client images were released via `ReleaseImageImmediately2()` and ensuring GPU imports
  // are terminal on the rest via `DisplayCompositor::PrepareLayersForGpuComposition()`. Main
  // thread only; every `ResolvedLayer::ImageContent::image` in the resolved layers must be
  // non-null (src/ui/scenic/lib/flatland/image_import/DESIGN.md#frame,
  // src/ui/scenic/lib/flatland/image_import/DESIGN.md#trusted-on-main).
  //
  // The borrowed `ImportedImage*` pointers inside the returned layers stay valid only until the
  // caller yields the main loop: the global `UberStructSystem` holds the images, and their
  // cleanup is posted to main
  // (src/ui/scenic/lib/flatland/image_import/DESIGN.md#ownership,
  // src/ui/scenic/lib/flatland/image_import/DESIGN.md#cleanup-on-main).
  // `ResolvedLayer::ImageContent::hint_damage_rects` spans have a stricter lifetime: they borrow
  // directly from the live `UberStruct`s in `UberStructSystem` and are invalidated immediately by
  // `UberStructSystem::UpdateInstances()`, `ForceUpdateAllSessions()`, or `RemoveSession()`
  // (src/ui/scenic/lib/flatland/image_import/DESIGN.md#ownership).
  Renderables PrepareRenderablesForGpuComposition(const FlatlandDisplay& display);

  static constexpr uint32_t kNumDisplayFramebuffers = 2;
  void AddDisplay(display::Display& display, uint32_t num_vmos = kNumDisplayFramebuffers);
  void RemoveDisplay(display::DisplayId display_id);

  const SceneState& scene_state_for_test() const { return scene_state_; }

 private:
  // Resolves the global scene graph reachable from `display` and culls occluded layers.
  Renderables ResolveAndCullLayers(const FlatlandDisplay& display);

  // Initialize all inspect::Nodes, so that the Engine state can be observed.
  void InitializeInspectObjects();

  // Tally the frame result so that it can be displayed via Inspect.
  void RecordFrameResult(DisplayCompositor::RenderFrameResult result);

  // Takes pending fences from `flatland_presenter_` and forwards them with `callback` to
  // `DisplayCompositor::SkipFrame()`.
  void SkipRender(uint64_t frame_number, scheduling::FramePresentedCallback callback);

  std::shared_ptr<flatland::DisplayCompositor> flatland_compositor_;
  std::shared_ptr<flatland::FlatlandPresenterImpl> flatland_presenter_;
  std::shared_ptr<flatland::UberStructSystem> uber_struct_system_;
  std::shared_ptr<flatland::LinkSystem> link_system_;

  // Backs the link maps built each frame.  `Engine` runs only on the main thread,
  // so an unsynchronized pool is safe.  Declared before any member that can hold
  // a container using this pool, so the pool outlives those containers.
  std::pmr::unsynchronized_pool_resource link_map_pool_;

  // Per-display cached scene state for multi-display rendering.
  struct PerDisplayRenderState {
    explicit PerDisplayRenderState(std::pmr::memory_resource* resource) : scene_state(resource) {}
    SceneState scene_state;
    TransformHandle last_root_transform;
  };

  PerDisplayRenderState& GetOrCreateDisplayState(display::DisplayId display_id);
  const std::shared_ptr<const types::ViewRef>& EnsureMultiDisplayForestRootViewRef();

  // Persistent global transform state used on every one-display frame (and single-display tests).
  // TODO(https://fxbug.dev/597931136): Deduplicate single-display and multi-display state/paths.
  SceneState scene_state_{&link_map_pool_};
  std::optional<display::DisplayId> single_display_id_;
  TransformHandle single_display_root_transform_;

  // Per-display persistent scene state used in multi-display frames.
  std::map<display::DisplayId, std::unique_ptr<PerDisplayRenderState>> per_display_states_;

  // Lazy synthetic ViewRef used as the forest root when merging >=2 disjoint display subtrees.
  // TODO(https://fxbug.dev/597933261): Evaluate true per-display ViewTree forest vs synthetic root.
  zx::eventpair multi_display_forest_root_control_;
  std::shared_ptr<const types::ViewRef> multi_display_forest_root_view_ref_;
  std::optional<uint64_t> multi_display_view_tree_generation_;

  // Displays that have rendered at least one non-empty frame (shared across 1-display and
  // multi-display paths).
  std::unordered_set<display::DisplayId> first_frame_rendered_displays_;

  // Displays that have previously rendered layers to `DisplayCompositor` and have not yet been
  // cleared to an empty scene or removed. Used to submit an empty `RenderData` when a display's
  // `FlatlandDisplay` closes while another display continues rendering.
  std::unordered_set<display::DisplayId> rendered_active_displays_;

  // The `scene_state_` link topology generation that the last generated view tree reflects.
  // Empty until the first view tree, which is always generated: a subtree generator may not
  // answer "no diff" the first time.
  std::optional<uint64_t> view_tree_link_topology_generation_;

  // Used to skip rendering until the display is added.
  std::map<display::DisplayId, bool> seen_display_ids_;
  std::map<display::DisplayId, uint64_t> display_add_generations_;
  uint64_t next_display_add_generation_ = 1;

  inspect::Node inspect_node_;
  inspect::LazyNode inspect_scene_dump_;
  inspect::Node inspect_frame_results_;
  inspect::UintProperty inspect_direct_display_frame_count_;
  inspect::UintProperty inspect_gpu_composition_frame_count_;
  inspect::UintProperty inspect_failed_frame_count_;
  GetRootTransformFunc get_root_transform_;

  async::Executor executor_;
};

}  // namespace flatland

#endif  // SRC_UI_SCENIC_LIB_FLATLAND_ENGINE_ENGINE_H_
