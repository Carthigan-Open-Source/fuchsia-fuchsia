// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/flatland/engine/engine.h"

#include <fidl/fuchsia.hardware.display.types/cpp/fidl.h>
#include <lib/async/cpp/time.h>
#include <lib/syslog/cpp/macros.h>

#include <cstddef>
#include <sstream>
#include <string>

#include "src/ui/scenic/lib/flatland/global_matrix_data.h"
#include "src/ui/scenic/lib/flatland/global_resolved_layers.h"
#include "src/ui/scenic/lib/flatland/global_topology_data.h"
#include "src/ui/scenic/lib/flatland/scene_dumper.h"
#include "src/ui/scenic/lib/scheduling/frame_scheduler.h"
#include "src/ui/scenic/lib/utils/check_is_on_thread.h"
#include "src/ui/scenic/lib/utils/helpers.h"
#include "src/ui/scenic/lib/utils/logging.h"
#include "src/ui/scenic/lib/utils/pmr_stack_arena.h"

// Hardcoded double buffering.
// TODO(https://fxbug.dev/42156567): make this configurable.  Even fancier: is it worth considering
// sharing a pool of framebuffers between multiple displays?  (assuming that their dimensions are
// similar, etc.)
static constexpr uint32_t kNumDisplayFramebuffers = 2;

namespace flatland {

Engine::Engine(std::shared_ptr<DisplayCompositor> flatland_compositor,
               std::shared_ptr<FlatlandPresenterImpl> flatland_presenter,
               std::shared_ptr<UberStructSystem> uber_struct_system,
               std::shared_ptr<LinkSystem> link_system, inspect::Node inspect_node,
               GetRootTransformFunc get_root_transform)
    : flatland_compositor_(std::move(flatland_compositor)),
      flatland_presenter_(std::move(flatland_presenter)),
      uber_struct_system_(std::move(uber_struct_system)),
      link_system_(std::move(link_system)),
      inspect_node_(std::move(inspect_node)),
      get_root_transform_(std::move(get_root_transform)),
      executor_(async_get_default_dispatcher()) {
  utils::CheckIsOnMainThread();
  FX_DCHECK(flatland_compositor_);
  FX_DCHECK(flatland_presenter_);
  FX_DCHECK(uber_struct_system_);
  FX_DCHECK(link_system_);
  InitializeInspectObjects();
}

constexpr char kSceneDump[] = "scene_dump";

void Engine::InitializeInspectObjects() {
  inspect_scene_dump_ = inspect_node_.CreateLazyValues(kSceneDump, [this] {
    utils::CheckIsOnMainThread();
    inspect::Inspector inspector;
    const auto root_transform = get_root_transform_();
    if (!root_transform) {
      inspector.GetRoot().CreateString(kSceneDump, "(No Root Transform)", &inspector);
      return fpromise::make_ok_promise(std::move(inspector));
    }

    SceneState scene_state(&link_map_pool_);
    GlobalTopologyData::LinkTopologyMap links(&link_map_pool_);
    const uint64_t link_topology_generation = link_system_->GetResolvedTopologyLinks(links);
    PrepareSceneState(scene_state, uber_struct_system_->Snapshot(), std::move(links),
                      link_topology_generation, link_system_->GetInstanceId(), *root_transform,
                      /*needs_full_rebuild=*/true);
    auto resolved_layers =
        ComputeGlobalResolvedLayers(scene_state.resolved_layer_stacks, scene_state.snapshot.map);
    std::ostringstream output;
    DumpScene(scene_state.snapshot.map, scene_state.topology_data, resolved_layers, output);
    inspector.GetRoot().CreateString(kSceneDump, output.str(), &inspector);
    return fpromise::make_ok_promise(std::move(inspector));
  });

  inspect_frame_results_ = inspect_node_.CreateChild("Frame result counts");
  inspect_direct_display_frame_count_ = inspect_frame_results_.CreateUint("Direct to display", 0);
  inspect_gpu_composition_frame_count_ = inspect_frame_results_.CreateUint("GPU composition", 0);
  inspect_failed_frame_count_ = inspect_frame_results_.CreateUint("Failed", 0);
}

void Engine::RenderScheduledFrame(uint64_t frame_number, zx::time presentation_time,
                                  const FlatlandDisplay* display,
                                  scheduling::FramePresentedCallback callback) {
  if (display == nullptr) {
    RenderScheduledFrame(frame_number, presentation_time, std::span<const FlatlandDisplay* const>{},
                         std::move(callback));
    return;
  }
  const FlatlandDisplay* displays[1] = {display};
  RenderScheduledFrame(frame_number, presentation_time,
                       std::span<const FlatlandDisplay* const>(displays, 1), std::move(callback));
}

Engine::PerDisplayRenderState& Engine::GetOrCreateDisplayState(display::DisplayId display_id) {
  auto [it, inserted] = per_display_states_.try_emplace(display_id, nullptr);
  if (inserted) {
    it->second = std::make_unique<PerDisplayRenderState>(&link_map_pool_);
  }
  return *it->second;
}

const std::shared_ptr<const types::ViewRef>& Engine::EnsureMultiDisplayForestRootViewRef() {
  if (!multi_display_forest_root_view_ref_) {
    zx::eventpair control_ref;
    zx::eventpair view_ref_ep;
    FX_CHECK(zx::eventpair::create(0, &control_ref, &view_ref_ep) == ZX_OK);
    FX_CHECK(control_ref.replace(ZX_DEFAULT_EVENTPAIR_RIGHTS & ~ZX_RIGHT_DUPLICATE,
                                 &multi_display_forest_root_control_) == ZX_OK);
    zx::eventpair restricted_view_ref_ep;
    FX_CHECK(view_ref_ep.replace(ZX_RIGHTS_BASIC, &restricted_view_ref_ep) == ZX_OK);
    multi_display_forest_root_view_ref_ = std::make_shared<const types::ViewRef>(
        fuchsia_ui_views::ViewRef(std::move(restricted_view_ref_ep)));
  }
  return multi_display_forest_root_view_ref_;
}

void Engine::RenderScheduledFrame(uint64_t frame_number, zx::time presentation_time,
                                  std::span<const FlatlandDisplay* const> displays,
                                  scheduling::FramePresentedCallback callback) {
  utils::CheckIsOnMainThread();

  std::vector<const FlatlandDisplay*> active_displays;
  active_displays.reserve(displays.size());
  for (const FlatlandDisplay* display : displays) {
    if (display != nullptr) {
      active_displays.push_back(display);
    }
  }

  if (active_displays.empty()) {
    FX_LOGS(INFO) << "No FlatlandDisplay; skipping render scheduled frame.";
    scene_state_.Clear();
    single_display_id_.reset();
    single_display_root_transform_ = TransformHandle();
    per_display_states_.clear();
    view_tree_link_topology_generation_.reset();
    multi_display_view_tree_generation_.reset();
    SkipRender(frame_number, std::move(callback));
    return;
  }

  static bool render_edge_flag = false;
  TRACE_COUNTER("gfx", "ScenicRender", 0, "", TA_UINT32(render_edge_flag = !render_edge_flag));
  // LINT.IfChange
  TRACE_DURATION("gfx", "RenderFrame", "frame_number", frame_number, "time",
                 presentation_time.get());
  TRACE_FLOW_STEP("gfx", "scenic_frame", frame_number);
  // LINT.ThenChange(//src/performance/lib/trace_processing/metrics/fps.py,//src/performance/lib/trace_processing/metrics/scenic.py)

  // Collect connected, non-dark displays that previously rendered layers and now lack an attached
  // `FlatlandDisplay`, so they can be switched to `empty_scene_layer` in this commit.
  std::vector<display::DisplayId> orphaned_clear_display_ids;
  if (!rendered_active_displays_.empty()) {
    for (display::DisplayId prev_id : rendered_active_displays_) {
      const bool present = std::ranges::any_of(
          active_displays,
          [prev_id](const FlatlandDisplay* d) { return d->display()->display_id() == prev_id; });
      if (present) {
        continue;
      }
      auto seen_it = seen_display_ids_.find(prev_id);
      if (seen_it != seen_display_ids_.end() && seen_it->second &&
          !flatland_compositor_->IsDisplayDark(prev_id)) {
        orphaned_clear_display_ids.push_back(prev_id);
      }
    }
  }

  // Fast single-display path: preserves exact existing `scene_state_` behavior and zero overhead.
  // TODO(https://fxbug.dev/597931136): Deduplicate single-display and multi-display render paths.
  if (active_displays.size() == 1) {
    const FlatlandDisplay* display = active_displays[0];
    display::Display* const hw_display = display->display();
    const display::DisplayId display_id = hw_display->display_id();

    if (!per_display_states_.empty()) {
      per_display_states_.clear();
      scene_state_.Clear();
      view_tree_link_topology_generation_.reset();
      multi_display_view_tree_generation_.reset();
    }
    if (single_display_id_ != display_id ||
        single_display_root_transform_ != display->root_transform()) {
      scene_state_.Clear();
      view_tree_link_topology_generation_.reset();
      single_display_id_ = display_id;
      single_display_root_transform_ = display->root_transform();
    }

    const uint64_t known_link_topology_generation = scene_state_.link_topology_generation;
    GlobalTopologyData::LinkTopologyMap links(&link_map_pool_);
    const uint64_t link_topology_generation =
        link_system_->GetResolvedTopologyLinksIfChanged(known_link_topology_generation, links);
    std::optional<GlobalTopologyData::LinkTopologyMap> new_links;
    if (link_topology_generation != known_link_topology_generation) {
      new_links = std::move(links);
    } else {
#ifndef NDEBUG
      TRACE_DURATION("gfx", "ValidateLinkTopologyChanges");
      if (link_system_->GetResolvedTopologyLinks(links) == link_topology_generation) {
        FX_DCHECK(links == scene_state_.links);
      }
#endif
    }
    const bool links_changed = link_topology_generation != scene_state_.link_topology_generation;
    const bool uber_structs_dirty = uber_struct_system_->MustRecomputeSceneState();
    const bool needs_full_rebuild = scene_state_.cleared || uber_structs_dirty || links_changed;
    if (needs_full_rebuild) {
      TRACE_INSTANT("gfx", "flatland::Engine::SceneStateRebuild", TRACE_SCOPE_THREAD, "cleared",
                    scene_state_.cleared, "uber_structs_dirty", uber_structs_dirty, "links_changed",
                    links_changed);
    }
    PrepareSceneState(scene_state_, uber_struct_system_->Snapshot(), std::move(new_links),
                      link_topology_generation, link_system_->GetInstanceId(),
                      display->root_transform(), needs_full_rebuild);

    if (auto it = seen_display_ids_.find(display_id);
        it == seen_display_ids_.end() || !it->second) {
      FLATLAND_VERBOSE_LOG << "Engine::RenderScheduledFrame() frame_number=" << frame_number
                           << " skipped: display not yet added";
      SkipRender(frame_number, std::move(callback));
      return;
    }

    if (flatland_compositor_->IsDisplayDark(display_id)) {
      FLATLAND_VERBOSE_LOG << "Engine::RenderScheduledFrame() frame_number=" << frame_number
                           << " skipped: display is dark";
      SkipRender(frame_number, std::move(callback));
      return;
    }

    constexpr size_t kFrameLayerArenaCapacity = 128;
    utils::PmrStackArena<kFrameLayerArenaCapacity * sizeof(ResolvedLayer)> frame_layer_arena;
    std::pmr::vector<ResolvedLayer> resolved_layers(frame_layer_arena.resource());
    resolved_layers.reserve(kFrameLayerArenaCapacity);
    ComputeGlobalResolvedLayers(resolved_layers, scene_state_.resolved_layer_stacks,
                                scene_state_.snapshot.map);

    if (utils::IsFlatlandVerboseLoggingEnabled()) {
      std::ostringstream str;
      str << "Engine::RenderScheduledFrame() frame_number=" << frame_number;
      if (!scene_state_.topology_data.topology_vector.empty()) {
        str << "\nRoot transform of global topology: "
            << scene_state_.topology_data.topology_vector[0];
      }
      str << "\nTopologically-sorted transforms and their corresponding parent transforms:";
      for (size_t i = 1; i < scene_state_.topology_data.topology_vector.size(); ++i) {
        str << "\n        " << scene_state_.topology_data.topology_vector[i] << " -> "
            << scene_state_.topology_data
                   .topology_vector[scene_state_.topology_data.parent_indices[i]];
      }
      str << "\nFrame display-list contains " << resolved_layers.size()
          << " resolved layers (in increasing Z-order):";
      for (const auto& layer : resolved_layers) {
        str << "\n        layer: " << layer;
      }
      FLATLAND_VERBOSE_LOG << str.str();
    }

    CullLayersInPlace(&resolved_layers, hw_display->width_in_px(), hw_display->height_in_px());

    if (!first_frame_rendered_displays_.contains(display_id)) {
      if (resolved_layers.empty()) {
        SkipRender(frame_number, std::move(callback));
        return;
      }
      first_frame_rendered_displays_.insert(display_id);
    }

    auto fences = flatland_presenter_->TakeFences();
    DisplayCompositor::RenderFrameResult frame_result;
    if (orphaned_clear_display_ids.empty()) {
      RenderData render_data = {
          .display_id = display_id,
          .layers = resolved_layers,
      };
      frame_result = flatland_compositor_->RenderFrame(
          frame_number, presentation_time, std::span<const RenderData>(&render_data, 1),
          std::move(fences.release_fences), std::move(fences.release_counters),
          std::move(fences.present_fences), std::move(callback));
    } else {
      std::vector<RenderData> render_data_list;
      render_data_list.reserve(1 + orphaned_clear_display_ids.size());
      render_data_list.push_back(RenderData{
          .display_id = display_id,
          .layers = resolved_layers,
      });
      for (display::DisplayId orphan_id : orphaned_clear_display_ids) {
        render_data_list.push_back(RenderData{
            .display_id = orphan_id,
            .layers = {},
        });
      }
      frame_result = flatland_compositor_->RenderFrame(
          frame_number, presentation_time, render_data_list, std::move(fences.release_fences),
          std::move(fences.release_counters), std::move(fences.present_fences),
          std::move(callback));
      for (display::DisplayId orphan_id : orphaned_clear_display_ids) {
        rendered_active_displays_.erase(orphan_id);
      }
    }
    if (!resolved_layers.empty()) {
      rendered_active_displays_.insert(display_id);
    } else {
      rendered_active_displays_.erase(display_id);
    }
    RecordFrameResult(frame_result);
    return;
  }

  // Multi-display path: prepare per-display SceneStates and submit all active non-dark displays.
  // TODO(https://fxbug.dev/597930984): Restore PMR stack-arena and per-frame allocation
  // optimizations in the multi-display path.
  if (!scene_state_.cleared) {
    scene_state_.Clear();
    single_display_id_.reset();
    single_display_root_transform_ = TransformHandle();
    view_tree_link_topology_generation_.reset();
    multi_display_view_tree_generation_.reset();
  }

  // Evict cached per-display states no longer in `active_displays`.
  for (auto it = per_display_states_.begin(); it != per_display_states_.end();) {
    const display::DisplayId cached_id = it->first;
    const bool present = std::ranges::any_of(
        active_displays,
        [cached_id](const FlatlandDisplay* d) { return d->display()->display_id() == cached_id; });
    if (!present) {
      it = per_display_states_.erase(it);
      multi_display_view_tree_generation_.reset();
    } else {
      ++it;
    }
  }

  const bool uber_structs_dirty = uber_struct_system_->MustRecomputeSceneState();
  GlobalTopologyData::LinkTopologyMap current_links(&link_map_pool_);
  const uint64_t link_topology_generation = link_system_->GetResolvedTopologyLinks(current_links);

  std::vector<std::vector<ResolvedLayer>> per_display_layers;
  per_display_layers.reserve(active_displays.size());
  std::vector<display::DisplayId> rendered_display_ids;
  rendered_display_ids.reserve(active_displays.size());

  for (const FlatlandDisplay* display : active_displays) {
    display::Display* const hw_display = display->display();
    const display::DisplayId display_id = hw_display->display_id();
    PerDisplayRenderState& state = GetOrCreateDisplayState(display_id);

    if (state.last_root_transform != display->root_transform()) {
      state.scene_state.Clear();
      state.last_root_transform = display->root_transform();
      multi_display_view_tree_generation_.reset();
    }

    const bool links_changed =
        link_topology_generation != state.scene_state.link_topology_generation;
    const bool needs_full_rebuild =
        state.scene_state.cleared || uber_structs_dirty || links_changed;
    std::optional<GlobalTopologyData::LinkTopologyMap> new_links;
    if (links_changed) {
      GlobalTopologyData::LinkTopologyMap links_copy(current_links, &link_map_pool_);
      new_links = std::move(links_copy);
    } else {
#ifndef NDEBUG
      TRACE_DURATION("gfx", "ValidateLinkTopologyChanges");
      FX_DCHECK(current_links == state.scene_state.links);
#endif
    }
    if (needs_full_rebuild) {
      TRACE_INSTANT("gfx", "flatland::Engine::SceneStateRebuild", TRACE_SCOPE_THREAD, "cleared",
                    state.scene_state.cleared, "uber_structs_dirty", uber_structs_dirty,
                    "links_changed", links_changed);
    }
    PrepareSceneState(state.scene_state, uber_struct_system_->Snapshot(), std::move(new_links),
                      link_topology_generation, link_system_->GetInstanceId(),
                      display->root_transform(), needs_full_rebuild);

    if (auto it = seen_display_ids_.find(display_id);
        it == seen_display_ids_.end() || !it->second) {
      FLATLAND_VERBOSE_LOG << "Engine::RenderScheduledFrame() frame_number=" << frame_number
                           << " display_id=" << display_id.value()
                           << " skipped: display not yet added";
      continue;
    }
    if (flatland_compositor_->IsDisplayDark(display_id)) {
      FLATLAND_VERBOSE_LOG << "Engine::RenderScheduledFrame() frame_number=" << frame_number
                           << " display_id=" << display_id.value() << " skipped: display is dark";
      continue;
    }

    std::vector<ResolvedLayer> resolved_layers = ComputeGlobalResolvedLayers(
        state.scene_state.resolved_layer_stacks, state.scene_state.snapshot.map);

    if (utils::IsFlatlandVerboseLoggingEnabled()) {
      std::ostringstream str;
      str << "Engine::RenderScheduledFrame() frame_number=" << frame_number
          << " display_id=" << display_id.value();
      if (!state.scene_state.topology_data.topology_vector.empty()) {
        str << "\nRoot transform of global topology: "
            << state.scene_state.topology_data.topology_vector[0];
      }
      str << "\nTopologically-sorted transforms and their corresponding parent transforms:";
      for (size_t i = 1; i < state.scene_state.topology_data.topology_vector.size(); ++i) {
        str << "\n        " << state.scene_state.topology_data.topology_vector[i] << " -> "
            << state.scene_state.topology_data
                   .topology_vector[state.scene_state.topology_data.parent_indices[i]];
      }
      str << "\nFrame display-list contains " << resolved_layers.size()
          << " resolved layers (in increasing Z-order):";
      for (const auto& layer : resolved_layers) {
        str << "\n        layer: " << layer;
      }
      FLATLAND_VERBOSE_LOG << str.str();
    }

    CullLayersInPlace(&resolved_layers, hw_display->width_in_px(), hw_display->height_in_px());

    if (!first_frame_rendered_displays_.contains(display_id)) {
      if (resolved_layers.empty()) {
        continue;
      }
      first_frame_rendered_displays_.insert(display_id);
    }

    per_display_layers.push_back(std::move(resolved_layers));
    rendered_display_ids.push_back(display_id);
  }

  if (rendered_display_ids.empty() && orphaned_clear_display_ids.empty()) {
    SkipRender(frame_number, std::move(callback));
    return;
  }

  std::vector<RenderData> render_data_list;
  render_data_list.reserve(rendered_display_ids.size() + orphaned_clear_display_ids.size());
  for (size_t i = 0; i < rendered_display_ids.size(); ++i) {
    render_data_list.push_back(RenderData{
        .display_id = rendered_display_ids[i],
        .layers = per_display_layers[i],
    });
    if (!per_display_layers[i].empty()) {
      rendered_active_displays_.insert(rendered_display_ids[i]);
    } else {
      rendered_active_displays_.erase(rendered_display_ids[i]);
    }
  }
  for (display::DisplayId orphan_id : orphaned_clear_display_ids) {
    render_data_list.push_back(RenderData{
        .display_id = orphan_id,
        .layers = {},
    });
    rendered_active_displays_.erase(orphan_id);
  }

  auto fences = flatland_presenter_->TakeFences();
  auto frame_result = flatland_compositor_->RenderFrame(
      frame_number, presentation_time, render_data_list, std::move(fences.release_fences),
      std::move(fences.release_counters), std::move(fences.present_fences), std::move(callback));
  RecordFrameResult(frame_result);
}

void Engine::RecordFrameResult(DisplayCompositor::RenderFrameResult result) {
  switch (result) {
    case DisplayCompositor::RenderFrameResult::kDirectToDisplay:
      inspect_direct_display_frame_count_.Add(1);
      break;
    case DisplayCompositor::RenderFrameResult::kGpuComposition:
      inspect_gpu_composition_frame_count_.Add(1);
      break;
    case DisplayCompositor::RenderFrameResult::kFailure:
      inspect_failed_frame_count_.Add(1);
      break;
  }
}

void Engine::UpdateLinkWatchersAfterViewTreePublished() {
  TRACE_DURATION("gfx", "flatland::Engine::UpdateLinkWatchersAfterViewTreePublished");
  utils::CheckIsOnMainThread();

  if (!per_display_states_.empty()) {
    GlobalTopologyData::TopologyVector combined_topology;
    const UberStruct::InstanceMap* snapshot_map = nullptr;
    for (const auto& [_, state] : per_display_states_) {
      if (!state->scene_state.cleared) {
        const auto& topo = state->scene_state.topology_data.topology_vector;
        combined_topology.insert(combined_topology.end(), topo.begin(), topo.end());
        if (snapshot_map == nullptr) {
          snapshot_map = &state->scene_state.snapshot.map;
        }
      }
    }
    const UberStruct::InstanceMap empty_map;
    link_system_->UpdateLinkWatchers(combined_topology, /*global_matrices=*/{},
                                     snapshot_map ? *snapshot_map : empty_map);
    return;
  }

  link_system_->UpdateLinkWatchers(scene_state_.topology_data.topology_vector,
                                   scene_state_.global_matrices, scene_state_.snapshot.map);
}

view_tree::GeneratedSubtreeSnapshot Engine::GenerateViewTreeSnapshot(
    const TransformHandle& root_transform) {
  TRACE_DURATION("gfx", "flatland::Engine::GenerateViewTreeSnapshot");
  utils::CheckIsOnMainThread();
  multi_display_view_tree_generation_.reset();
  FX_DCHECK(scene_state_.topology_data.topology_vector.empty() ||
            scene_state_.topology_data.topology_vector.front() == root_transform);

  // Compare the link generation that `scene_state_` was built at, not the `LinkSystem`'s current
  // one. A link can change on a session thread after `RenderScheduledFrame()`; recording that
  // newer generation here would make the next frame, which rebuilds `scene_state_` with the
  // change, answer "no diff".
  const uint64_t link_topology_generation = scene_state_.link_topology_generation;
  if (!uber_struct_system_->MustRecomputeViewTree() &&
      view_tree_link_topology_generation_ == link_topology_generation) {
    return view_tree::SubtreeSnapshotNoDiff();
  }
  view_tree_link_topology_generation_ = link_topology_generation;

  // Built only when regenerating, which most frames do not.
  GlobalTopologyData::ChildToParentTransformMap link_child_to_parent_transform_map(&link_map_pool_);
  link_system_->GetLinkChildToParentTransformMap(link_child_to_parent_transform_map);

  const auto& uber_struct_snapshot = scene_state_.snapshot;
  const auto& topology_data = scene_state_.topology_data;
  const auto& global_matrices = scene_state_.global_matrices;
  const auto& global_clip_regions = scene_state_.clip_regions;

  auto hit_regions =
      ComputeGlobalHitRegions(topology_data.topology_vector, topology_data.parent_indices,
                              global_matrices, uber_struct_snapshot.map);

  return flatland::GlobalTopologyData::GenerateViewTreeSnapshot(
      topology_data, uber_struct_snapshot.map, std::move(hit_regions), global_clip_regions,
      global_matrices, link_child_to_parent_transform_map);
}

view_tree::GeneratedSubtreeSnapshot Engine::GenerateViewTreeSnapshot(
    std::span<const std::shared_ptr<FlatlandDisplay>> displays) {
  TRACE_DURATION("gfx", "flatland::Engine::GenerateViewTreeSnapshot[multi]");
  utils::CheckIsOnMainThread();

  // TODO(https://fxbug.dev/597931136): Deduplicate single-display and multi-display ViewTree
  // generation.
  std::vector<const FlatlandDisplay*> non_null_displays;
  non_null_displays.reserve(displays.size());
  for (const auto& display : displays) {
    if (display) {
      non_null_displays.push_back(display.get());
    }
  }

  if (non_null_displays.empty()) {
    view_tree_link_topology_generation_.reset();
    multi_display_view_tree_generation_.reset();
    return std::make_unique<view_tree::SubtreeSnapshot>();
  }
  if (non_null_displays.size() == 1) {
    multi_display_view_tree_generation_.reset();
    return GenerateViewTreeSnapshot(non_null_displays[0]->root_transform());
  }

  view_tree_link_topology_generation_.reset();

  // Check if any per-display link generation, root transform, or UberStruct ViewTree changed.
  uint64_t combined_generation = 0;
  for (const FlatlandDisplay* display : non_null_displays) {
    auto it = per_display_states_.find(display->display()->display_id());
    if (it != per_display_states_.end() && !it->second->scene_state.cleared) {
      const uint64_t entry = it->second->scene_state.link_topology_generation ^
                             (display->display()->display_id().value() << 32) ^
                             (display->root_transform().GetInstanceId() << 16) ^
                             display->root_transform().GetTransformId();
      combined_generation ^=
          entry + 0x9e3779b97f4a7c15ULL + (combined_generation << 6) + (combined_generation >> 2);
    }
  }
  if (!uber_struct_system_->MustRecomputeViewTree() &&
      multi_display_view_tree_generation_ == combined_generation) {
    return view_tree::SubtreeSnapshotNoDiff();
  }
  multi_display_view_tree_generation_ = combined_generation;

  GlobalTopologyData::ChildToParentTransformMap link_child_to_parent_transform_map(&link_map_pool_);
  link_system_->GetLinkChildToParentTransformMap(link_child_to_parent_transform_map);

  std::vector<std::unique_ptr<view_tree::SubtreeSnapshot>> non_empty_subtrees;
  non_empty_subtrees.reserve(displays.size());
  for (const auto& display : displays) {
    if (!display) {
      continue;
    }
    auto it = per_display_states_.find(display->display()->display_id());
    if (it == per_display_states_.end() || it->second->scene_state.cleared) {
      continue;
    }
    const SceneState& state = it->second->scene_state;
    auto hit_regions = ComputeGlobalHitRegions(state.topology_data.topology_vector,
                                               state.topology_data.parent_indices,
                                               state.global_matrices, state.snapshot.map);
    auto subtree = flatland::GlobalTopologyData::GenerateViewTreeSnapshot(
        state.topology_data, state.snapshot.map, std::move(hit_regions), state.clip_regions,
        state.global_matrices, link_child_to_parent_transform_map);
    if (subtree && !subtree->view_tree.empty() && subtree->root != ZX_KOID_INVALID) {
      non_empty_subtrees.push_back(std::move(subtree));
    }
  }

  if (non_empty_subtrees.empty()) {
    return std::make_unique<view_tree::SubtreeSnapshot>();
  }
  if (non_empty_subtrees.size() == 1) {
    return std::move(non_empty_subtrees[0]);
  }

  const auto& forest_root_view_ref = EnsureMultiDisplayForestRootViewRef();
  const zx_koid_t forest_root_koid = forest_root_view_ref->koid();

  auto merged = std::make_unique<view_tree::SubtreeSnapshot>();
  merged->root = forest_root_koid;

  view_tree::ViewNode forest_root{
      .parent = ZX_KOID_INVALID,
      .is_focusable = true,
      .is_multi_display_forest_root = true,
      .view_ref = forest_root_view_ref,
      .debug_name = "MultiDisplayForestRoot",
  };

  struct SubtreeHitEntry {
    std::unordered_set<zx_koid_t> nodes;
    view_tree::SubtreeHitTester hit_tester;
  };
  auto hit_entries = std::make_shared<std::vector<SubtreeHitEntry>>();
  hit_entries->reserve(non_empty_subtrees.size());

  for (auto& subtree : non_empty_subtrees) {
    forest_root.children.insert(subtree->root);

    SubtreeHitEntry entry;
    entry.nodes.reserve(subtree->view_tree.size());
    for (auto& [koid, node] : subtree->view_tree) {
      entry.nodes.insert(koid);
      if (koid == subtree->root) {
        node.parent = forest_root_koid;
      }
      merged->view_tree.emplace(koid, std::move(node));
    }
    entry.hit_tester = std::move(subtree->hit_tester);
    hit_entries->push_back(std::move(entry));

    for (zx_koid_t unconnected : subtree->unconnected_views) {
      merged->unconnected_views.insert(unconnected);
    }
    for (const auto& boundary : subtree->tree_boundaries) {
      merged->tree_boundaries.insert(boundary);
    }
  }

  // Remove any view that was unconnected in one display's walk but connected in another display's.
  for (const auto& [koid, _] : merged->view_tree) {
    merged->unconnected_views.erase(koid);
  }
  merged->view_tree.emplace(forest_root_koid, std::move(forest_root));

  merged->hit_tester = [hit_entries](zx_koid_t start_node, glm::vec2 local_point,
                                     bool is_semantic_hit_test) -> view_tree::SubtreeHitTestResult {
    for (const auto& entry : *hit_entries) {
      if (entry.hit_tester && entry.nodes.contains(start_node)) {
        return entry.hit_tester(start_node, local_point, is_semantic_hit_test);
      }
    }
    return {};
  };

  return merged;
}

Renderables Engine::ResolveAndCullLayers(const FlatlandDisplay& display) {
  utils::CheckIsOnMainThread();

  TransformHandle root = display.root_transform();

  SceneState scene_state(&link_map_pool_);
  GlobalTopologyData::LinkTopologyMap links(&link_map_pool_);
  const uint64_t link_topology_generation = link_system_->GetResolvedTopologyLinks(links);
  PrepareSceneState(scene_state, uber_struct_system_->Snapshot(), std::move(links),
                    link_topology_generation, link_system_->GetInstanceId(), root,
                    /*needs_full_rebuild=*/true);
  const auto hw_display = display.display();

  auto resolved_layers =
      ComputeGlobalResolvedLayers(scene_state.resolved_layer_stacks, scene_state.snapshot.map);

  CullLayersInPlace(&resolved_layers, hw_display->width_in_px(), hw_display->height_in_px());
  return resolved_layers;
}

bool Engine::HasRenderables(const FlatlandDisplay& display) {
  auto resolved_layers = ResolveAndCullLayers(display);

  for (const auto& layer : resolved_layers) {
    if (const auto* img = std::get_if<ResolvedLayer::ImageContent>(&layer.content)) {
      FX_CHECK(img->image != nullptr);
      if (!img->image->released()) {
        return true;
      }
    } else {
      return true;
    }
  }
  return false;
}

// TODO(https://fxbug.dev/42162342) If we put Screenshot on its own thread, we should make this
// call thread safe (src/ui/scenic/lib/flatland/image_import/DESIGN.md#trusted-on-main,
// src/ui/scenic/lib/flatland/image_import/DESIGN.md#frame,
// src/ui/scenic/lib/flatland/image_import/DESIGN.md#ownership,
// src/ui/scenic/lib/flatland/image_import/DESIGN.md#cleanup-on-main).
Renderables Engine::PrepareRenderablesForGpuComposition(const FlatlandDisplay& display) {
  auto resolved_layers = ResolveAndCullLayers(display);

  flatland_compositor_->PrepareLayersForGpuComposition(resolved_layers);

  return resolved_layers;
}

void Engine::PrepareSceneState(SceneState& scene_state, UberStructSnapshot snapshot,
                               std::optional<GlobalTopologyData::LinkTopologyMap> links,
                               uint64_t link_topology_generation,
                               TransformHandle::InstanceId link_system_id,
                               TransformHandle root_transform, bool needs_full_rebuild) {
  TRACE_DURATION("gfx", "flatland::Engine::PrepareSceneState", "needs_full_rebuild",
                 needs_full_rebuild);
  // Called by the inspect scene dump as well as the frame path;
  // `link_map_pool_` needs the main thread.
  utils::CheckIsOnMainThread();
  FX_CHECK(links || !scene_state.cleared) << "A cleared scene state holds no links to keep";
  FX_CHECK(links || scene_state.link_topology_generation == link_topology_generation)
      << "Cached links cannot be reused across link topology generations";
  if (!needs_full_rebuild) {
    FX_CHECK(!scene_state.cleared)
        << "Memoization check failed: scene state is cleared when needs_full_rebuild is false";
#ifndef NDEBUG
    const std::optional<std::string> stale_input = FindStaleSceneStateInput(
        scene_state, snapshot, links ? *links : scene_state.links, root_transform);
    FX_DCHECK(!stale_input) << "Memoization check failed with needs_full_rebuild false: "
                            << *stale_input;
#endif
  }

  // No `scene_state.Clear()`: each computation below clears its own output, and the cached
  // `links` must survive when `needs_full_rebuild` is triggered by an `UberStruct` change while
  // the link topology generation is unchanged (`links == std::nullopt`).
  scene_state.snapshot = std::move(snapshot);
  // Move rather than copy: the caller's map and `scene_state.links` normally share
  // `link_map_pool_`, so the pmr move assignment steals the nodes; with different resources it
  // falls back to moving element by element.
  if (links) {
    scene_state.links = std::move(*links);
  }
  scene_state.link_topology_generation = link_topology_generation;

  if (!needs_full_rebuild) {
    return;
  }

  GlobalTopologyData::ComputeGlobalTopologyData(/*output=*/scene_state.topology_data,
                                                scene_state.snapshot.map, scene_state.links,
                                                link_system_id, root_transform);

  ComputeGlobalMatrices(/*output=*/scene_state.global_matrices,
                        scene_state.topology_data.topology_vector,
                        scene_state.topology_data.parent_indices, scene_state.snapshot.map);

  ComputeGlobalTransformClipRegions(
      /*output=*/scene_state.clip_regions, scene_state.topology_data.topology_vector,
      scene_state.topology_data.parent_indices, scene_state.global_matrices,
      scene_state.snapshot.map);

  ComputeGlobalOpacityValues(/*output=*/scene_state.opacities,
                             scene_state.topology_data.topology_vector,
                             scene_state.topology_data.parent_indices, scene_state.snapshot.map);

  ComputeGlobalResolvedLayerStacks(/*output=*/scene_state.resolved_layer_stacks,
                                   scene_state.topology_data, scene_state.snapshot.map,
                                   scene_state.global_matrices, scene_state.clip_regions,
                                   scene_state.opacities);

  ++scene_state.rebuild_count;
  scene_state.cleared = false;
}

std::optional<std::string> Engine::FindStaleSceneStateInput(
    const SceneState& scene_state, const UberStructSnapshot& snapshot,
    const GlobalTopologyData::LinkTopologyMap& links, TransformHandle root_transform) {
  TRACE_DURATION("gfx", "flatland::Engine::FindStaleSceneStateInput");
  if (scene_state.cleared) {
    return "scene state is cleared";
  }
  if (scene_state.links != links) {
    return "links map changed";
  }
  // If `topology_vector` is empty, the previous root session had not yet published an
  // `UberStruct`; the topology only becomes non-empty once `snapshot.map` contains
  // `root_transform`'s session.
  if (scene_state.topology_data.topology_vector.empty()
          ? snapshot.map.contains(root_transform.GetInstanceId())
          : scene_state.topology_data.topology_vector.front() != root_transform) {
    return "root transform changed";
  }
  if (scene_state.snapshot.map.size() != snapshot.map.size()) {
    return "session count changed";
  }
  // Returns true if `handle` is absent from both maps, or present in both with equal values.
  const auto entries_match = [](const auto& old_map, const auto& new_map,
                                const TransformHandle& handle) {
    const auto old_entry = old_map.find(handle);
    const auto new_entry = new_map.find(handle);
    if (old_entry == old_map.end() || new_entry == new_map.end()) {
      return old_entry == old_map.end() && new_entry == new_map.end();
    }
    return old_entry->second == new_entry->second;
  };
  for (const auto& [session_id, new_uber] : snapshot.map) {
    const auto old_it = scene_state.snapshot.map.find(session_id);
    if (old_it == scene_state.snapshot.map.end()) {
      std::ostringstream stale;
      stale << "new session " << session_id << " appeared";
      return stale.str();
    }
    const auto& old_uber = old_it->second;
    if (old_uber.get() == new_uber.get()) {
      continue;
    }
    if (old_uber->local_topology != new_uber->local_topology) {
      std::ostringstream stale;
      stale << "local_topology changed for session " << session_id;
      return stale.str();
    }
    // Compare only entries the topology reaches: `Present()` publishes every entry a session
    // holds, but the transform stage reads them only for handles in `local_topology`, so an
    // entry of an unreachable transform appearing or disappearing is not a change of input.
    for (const auto& entry : new_uber->local_topology) {
      const char* changed = nullptr;
      if (!entries_match(old_uber->local_matrices, new_uber->local_matrices, entry.handle)) {
        changed = "local_matrices";
      } else if (!entries_match(old_uber->local_clip_regions, new_uber->local_clip_regions,
                                entry.handle)) {
        changed = "local_clip_regions";
      } else if (!entries_match(old_uber->local_opacity_values, new_uber->local_opacity_values,
                                entry.handle)) {
        changed = "local_opacity_values";
      }
      if (changed) {
        std::ostringstream stale;
        stale << changed << " changed for session " << session_id << " transform " << entry.handle;
        return stale.str();
      }
    }
  }
  // The stack-hosting set is also cached state: `ComputeGlobalResolvedLayerStacks()` reads
  // only `layer_stacks` membership from the snapshot, so recomputing it from the cached
  // transform vectors and the new snapshot catches a transform that gained or lost a stack,
  // which none of the per-session fields above would show.
  std::vector<ResolvedLayerStack> expected_layer_stacks;
  expected_layer_stacks.reserve(scene_state.resolved_layer_stacks.size());
  ComputeGlobalResolvedLayerStacks(expected_layer_stacks, scene_state.topology_data, snapshot.map,
                                   scene_state.global_matrices, scene_state.clip_regions,
                                   scene_state.opacities);
  if (scene_state.resolved_layer_stacks != expected_layer_stacks) {
    return "set of stack-hosting transforms changed";
  }
  return std::nullopt;
}

void Engine::SceneState::Clear() {
  TRACE_DURATION("gfx", "flatland::Engine::SceneState::Clear");
  {
    TRACE_DURATION("gfx", "flatland::Engine::SceneState::Clear[snapshot]");
    snapshot.map.clear();
  }
  {
    TRACE_DURATION("gfx", "flatland::Engine::SceneState::Clear[links]");
    links.clear();
    link_topology_generation = 0;
  }
  {
    TRACE_DURATION("gfx", "flatland::Engine::SceneState::Clear[topology_data]");
    topology_data.Clear();
  }
  {
    TRACE_DURATION("gfx", "flatland::Engine::SceneState::Clear[global_matrices]");
    global_matrices.clear();
  }
  {
    TRACE_DURATION("gfx", "flatland::Engine::SceneState::Clear[clip_regions]");
    clip_regions.clear();
  }
  {
    TRACE_DURATION("gfx", "flatland::Engine::SceneState::Clear[opacities]");
    opacities.clear();
  }
  {
    TRACE_DURATION("gfx", "flatland::Engine::SceneState::Clear[resolved_layer_stacks]");
    resolved_layer_stacks.clear();
  }
  cleared = true;
}

void Engine::SkipRender(uint64_t frame_number, scheduling::FramePresentedCallback callback) {
  TRACE_DURATION("gfx", "flatland::Engine::SkipRender");
  utils::CheckIsOnMainThread();

  auto fences = flatland_presenter_->TakeFences();
  flatland_compositor_->SkipFrame(frame_number, std::move(fences.release_fences),
                                  std::move(fences.release_counters),
                                  std::move(fences.present_fences), std::move(callback));
}

void Engine::AddDisplay(display::Display& display, uint32_t num_vmos) {
  utils::CheckIsOnMainThread();

  const display::DisplayId display_id = display.display_id();
  auto [it, inserted] = seen_display_ids_.emplace(display_id, false);
  if (!inserted) {
    return;
  }

  const uint64_t generation = next_display_add_generation_++;
  display_add_generations_[display_id] = generation;

  // This display has _not_ been added to the DisplayCompositor yet.
  DisplayInfo display_info{
      .dimensions = glm::uvec2{display.width_in_px(), display.height_in_px()},
      .formats = display.pixel_formats(),
      .max_layer_count = display.max_layer_count(),
  };
  fpromise::promise<> promise =
      flatland_compositor_->AddDisplay(&display, display_info, num_vmos)
          .and_then([this, display_id, generation] {
            auto gen_it = display_add_generations_.find(display_id);
            if (gen_it == display_add_generations_.end() || gen_it->second != generation) {
              return;
            }
            if (auto seen_it = seen_display_ids_.find(display_id);
                seen_it != seen_display_ids_.end()) {
              seen_it->second = true;
            }
          });
  executor_.schedule_task(std::move(promise));
}

void Engine::RemoveDisplay(display::DisplayId display_id) {
  utils::CheckIsOnMainThread();
  seen_display_ids_.erase(display_id);
  display_add_generations_.erase(display_id);
  first_frame_rendered_displays_.erase(display_id);
  rendered_active_displays_.erase(display_id);
  per_display_states_.erase(display_id);
  if (single_display_id_ == display_id) {
    scene_state_.Clear();
    single_display_id_.reset();
    single_display_root_transform_ = TransformHandle();
  }
  view_tree_link_topology_generation_.reset();
  multi_display_view_tree_generation_.reset();
  flatland_compositor_->RemoveDisplay(display_id);
}

}  // namespace flatland
