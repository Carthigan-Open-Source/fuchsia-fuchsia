// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/flatland/engine/display_compositor.h"

#include <fidl/fuchsia.hardware.display.types/cpp/fidl.h>
#include <fidl/fuchsia.hardware.display/cpp/fidl.h>
#include <fidl/fuchsia.images2/cpp/fidl.h>
#include <fidl/fuchsia.math/cpp/fidl.h>
#include <fidl/fuchsia.sysmem2/cpp/fidl.h>
#include <lib/async/default.h>
#include <lib/async/time.h>
#include <lib/fidl/cpp/wire/status.h>
#include <lib/fit/defer.h>
#include <lib/fpromise/promise.h>
#include <lib/trace/event.h>
#include <zircon/status.h>

#include <algorithm>
#include <array>
#include <cstdint>
#include <format>
#include <memory_resource>
#include <utility>
#include <vector>

#include "src/lib/fsl/handles/object_info.h"
#include "src/ui/scenic/lib/allocation/id.h"
#include "src/ui/scenic/lib/display/util.h"
#include "src/ui/scenic/lib/flatland/buffers/util.h"
#include "src/ui/scenic/lib/utils/fidl_array_cast.h"
#include "src/ui/scenic/lib/utils/helpers.h"
#include "src/ui/scenic/lib/utils/logging.h"
#include "src/ui/scenic/lib/utils/pmr_stack_arena.h"

namespace flatland {

using allocation::BufferCollectionUsage;

namespace {

// Debugging color used to highlight images that have gone through the GPU rendering path.
const std::array<float, 4> kGpuRenderingDebugColor = {0.9f, 0.5f, 0.5f, 1.f};

bool IsReleasedImageLayer(const ResolvedLayer& layer) {
  if (const auto* img = std::get_if<ResolvedLayer::ImageContent>(&layer.content)) {
    FX_CHECK(img->image != nullptr);
    return img->image->released();
  }
  return false;
}

}  // namespace

DisplayCompositor::DisplayCompositor(async_dispatcher_t* main_dispatcher,
                                     std::shared_ptr<display::CoordinatorProxy> coordinator_proxy,
                                     const std::shared_ptr<Renderer>& renderer,
                                     fidl::WireClient<fuchsia_sysmem2::Allocator> sysmem_allocator,
                                     std::shared_ptr<EngineImageImporter> image_importer,
                                     const DisplayCompositorConfig& config)
    : display_coordinator_shared_ptr_(std::move(coordinator_proxy)),
      display_coordinator_(
          (FX_CHECK(display_coordinator_shared_ptr_), *display_coordinator_shared_ptr_)),
      renderer_(renderer),
      image_importer_(std::move(image_importer)),
      release_fence_manager_(main_dispatcher),
      sysmem_allocator_(std::move(sysmem_allocator)),
      main_dispatcher_(main_dispatcher),
      config_(config) {
  FX_CHECK(main_dispatcher_);
  FX_CHECK(renderer_);
  FX_CHECK(image_importer_);
  FX_CHECK(sysmem_allocator_.is_valid());
}

DisplayCompositor::~DisplayCompositor() {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());

  // Destroy all of the display layers.
  //
  // TODO(https://fxbug.dev/447261550): this is really bad. Luckily it doesn't impact production.
  const fidl::OneWayStatus discard_result = display_coordinator_.raw().sync()->DiscardConfig();
  if (!discard_result.ok()) {
    FX_LOGS(ERROR) << "Failed to call FIDL DiscardConfig method: "
                   << discard_result.status_string();
  }
  for (const auto& [_, data] : display_engine_data_map_) {
    fidl::OneWayStatus result =
        display_coordinator_.raw()->DestroyLayer(data.empty_scene_layer.ToFidl());
    if (!result.ok()) {
      FX_LOGS(ERROR) << "Failed to call FIDL DestroyLayer method: " << result.status_string();
    }
    for (const display::LayerId& layer : data.layers) {
      result = display_coordinator_.raw()->DestroyLayer(layer.ToFidl());
      if (!result.ok()) {
        FX_LOGS(ERROR) << "Failed to call FIDL DestroyLayer method: " << result.status_string();
      }
    }
    for (const auto& event_data : data.frame_event_datas) {
      result = display_coordinator_.raw()->ReleaseEvent(event_data.wait_id.ToFidl());
      if (!result.ok()) {
        FX_LOGS(ERROR) << "Failed to call FIDL ReleaseEvent on wait event ("
                       << event_data.wait_id.value() << "): " << result.status_string();
      }
    }
  }

  // TODO(https://fxbug.dev/42063495): Release `render_targets` and `protected_render_targets`
  // collections and images.
}

void DisplayCompositor::PrepareLayersForGpuComposition(std::vector<ResolvedLayer>& layers) {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());

  // Drop layers whose image was released by `ReleaseImageImmediately2()`. One read on the main
  // thread suffices; see the class comment on `EngineImageImporter`
  // (image_import/DESIGN.md#frame, image_import/DESIGN.md#trusted-on-main).
  const uint64_t dropped_released_layers = std::erase_if(layers, IsReleasedImageLayer);
  TRACE_COUNTER("gfx", "Scenic dropped released layers", 0, "count",
                TA_UINT64(dropped_released_layers));

  utils::PmrStackArena<8192> arena;
  std::pmr::vector<ImportedImage*> raw_images(arena.resource());
  raw_images.reserve(layers.size());
  for (const auto& layer : layers) {
    if (const auto* img = std::get_if<ResolvedLayer::ImageContent>(&layer.content)) {
      raw_images.push_back(img->image);
    }
  }
  std::pmr::vector<ImportedImage*> unique_images(arena.resource());
  DeduplicateImages(raw_images, unique_images);
  image_importer_->PrepareForGpuComposition(unique_images);
}

void DisplayCompositor::SetDisplayLayers(const display::DisplayId display_id,
                                         std::span<const display::LayerId> layers) {
  TRACE_DURATION("gfx", "flatland::DisplayCompositor::SetDisplayLayers");
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());
  FX_DCHECK(display_coordinator_.is_valid());

  display_coordinator_.SetDisplayLayers(display_id, layers);
}

void DisplayCompositor::SetEmptySceneDisplayLayers(const display::DisplayId display_id,
                                                   DisplayEngineData& data) {
  // The color config is set every time the layer is shown, not only once when the display is
  // added: if the config that shows it fails, the proxy discards the layer's draft config. Setting
  // an unchanged config sends no FIDL call.
  display_coordinator_.SetLayerColorConfig(
      data.empty_scene_layer,
      {.format = fuchsia_images2::PixelFormat::kB8G8R8A8, .bytes = {0, 0, 0, 255, 0, 0, 0, 0}},
      data.empty_scene_destination);
  SetDisplayLayers(display_id, std::span<const display::LayerId>(&data.empty_scene_layer, 1));
}

void DisplayCompositor::ApplyLayerColor(const display::LayerId& layer_id, const SrcToDest& geometry,
                                        const std::array<float, 4>& color,
                                        const types::BlendMode& blend_mode) {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());
  FX_DCHECK(display_coordinator_.is_valid());

  // Convert `color`, the solid color already multiplied by the layer's multiply color, from
  // normalized floats to `uint8_t`s in [0, 255].
  //
  // A `kReplace` fill writes its premultiplied RGB without blending, so nothing below it shows
  // through, and the alpha it leaves in the output is not displayed. Sending alpha 0xff therefore
  // gives the same pixels on the display path as on the GPU path, even for a translucent color.
  //
  // `color` is RGBA, as Flatland stores solid colors. `kB8G8R8A8` stores blue in byte 0.
  const bool is_replace = blend_mode == types::BlendMode::kReplace();
  const fidl::Array<uint8_t, 8> color_bytes = {
      static_cast<uint8_t>(255 * color[2]),
      static_cast<uint8_t>(255 * color[1]),
      static_cast<uint8_t>(255 * color[0]),
      is_replace ? uint8_t{0xff} : static_cast<uint8_t>(255 * color[3]),
      0,
      0,
      0,
      0,
  };

  const display::Rectangle display_destination({
      .x = static_cast<int32_t>(geometry.dest.x()),
      .y = static_cast<int32_t>(geometry.dest.y()),
      .width = static_cast<int32_t>(geometry.dest.width()),
      .height = static_cast<int32_t>(geometry.dest.height()),
  });

  display_coordinator_.SetLayerColorConfig(
      layer_id, {.format = fuchsia_images2::PixelFormat::kB8G8R8A8, .bytes = color_bytes},
      display_destination);
}

void DisplayCompositor::StageLayerPrimaryLayout(const display::LayerId& layer_id,
                                                const ResolvedLayer& layer,
                                                const uint32_t tiling_type) {
  TRACE_DURATION("gfx", "flatland::DisplayCompositor::StageLayerPrimaryLayout");
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());
  FX_DCHECK(display_coordinator_.is_valid());
  FX_DCHECK(std::holds_alternative<ResolvedLayer::ImageContent>(layer.content));

  const auto& image = std::get<ResolvedLayer::ImageContent>(layer.content);
  const auto [src, dst] = DisplaySrcDstFrames::New(layer.geometry);
  FX_DCHECK(src.width() && src.height()) << "Source frame cannot be empty.";
  FX_DCHECK(dst.width() && dst.height()) << "Destination frame cannot be empty.";

  const types::Extent2 image_extent(
      {.width = static_cast<int32_t>(image.width), .height = static_cast<int32_t>(image.height)});
  display_coordinator_.SetLayerPrimaryConfig(layer_id, image_extent, tiling_type);
  display_coordinator_.SetLayerPrimaryPosition(layer_id, layer.geometry.transform, src, dst);
  display_coordinator_.SetLayerPrimaryAlpha(layer_id, layer.blend_mode, layer.multiply_color[3]);
}

void DisplayCompositor::ApplyLayerImage(const display::LayerId& layer_id,
                                        const ResolvedLayer& layer, const uint32_t tiling_type,
                                        const display::EventId& wait_id) {
  TRACE_DURATION("gfx", "flatland::DisplayCompositor::ApplyLayerImage");
  StageLayerPrimaryLayout(layer_id, layer, tiling_type);
  const auto& image = std::get<ResolvedLayer::ImageContent>(layer.content);
  display_coordinator_.SetLayerImage(layer_id, display::ImageId(image.image_id), wait_id);
}

display::WireConfigStamp DisplayCompositor::NextConfigStamp() {
  const display::WireConfigStamp config_stamp = next_config_stamp_;
  next_config_stamp_ = display::WireConfigStamp(next_config_stamp_.value + 1);
  return config_stamp;
}

void DisplayCompositor::RecordPendingConfig(const display::WireConfigStamp config_stamp,
                                            const uint64_t frame_number,
                                            const uint64_t trace_flow_id,
                                            std::vector<display::DisplayId> rendered_displays) {
  pending_apply_configs_.push_back({
      .config_stamp = config_stamp,
      .frame_number = frame_number,
      .trace_flow_id = trace_flow_id,
      .remaining_displays = std::move(rendered_displays),
  });
}

void DisplayCompositor::RetirePendingConfigsForDisplay(
    display::DisplayId display_id, zx::time_monotonic timestamp,
    std::optional<display::WireConfigStamp> up_to_stamp) {
  auto end = pending_apply_configs_.end();
  if (up_to_stamp.has_value()) {
    end = std::ranges::find_if(pending_apply_configs_,
                               [stamp = *up_to_stamp](const ApplyConfigInfo& info) {
                                 return info.config_stamp.value > stamp.value;
                               });
  }

  for (auto it = pending_apply_configs_.begin(); it != end; ++it) {
    std::erase(it->remaining_displays, display_id);
  }

  // Retire every prefix entry whose target displays have all acknowledged (or gone dark/removed).
  auto retire_end = pending_apply_configs_.begin();
  while (retire_end != pending_apply_configs_.end() && retire_end->remaining_displays.empty()) {
    ++retire_end;
  }
  if (retire_end == pending_apply_configs_.begin()) {
    return;
  }

  if (TRACE_CATEGORY_ENABLED("gfx")) {
    // TODO(https://fxbug.dev/594860215): emit all `render_frame_to_vsync` flow ends before calling
    // `release_fence_manager_.OnDisplayConfigLatched()` so child duration slices emitted by
    // frame-presented callbacks cannot steal flow attachment from subsequent entries in a
    // coalesced latch.
    for (auto it = pending_apply_configs_.begin(); it != retire_end; ++it) {
      if (it->trace_flow_id) {
        TRACE_FLOW_END("gfx", "render_frame_to_vsync", it->trace_flow_id);
      }
    }
  }
  for (auto it = pending_apply_configs_.begin(); it != retire_end; ++it) {
    release_fence_manager_.OnDisplayConfigLatched(it->frame_number, timestamp);
  }
  pending_apply_configs_.erase(pending_apply_configs_.begin(), retire_end);
}

zx::result<display::WireConfigStamp> DisplayCompositor::ApplyConfig(
    uint64_t frame_number, uint64_t trace_flow_id,
    std::vector<display::DisplayId> rendered_displays) {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());
  FX_DCHECK(display_coordinator_.is_valid());

  const display::WireConfigStamp config_stamp = NextConfigStamp();

  FLATLAND_VERBOSE_LOG << "DisplayCompositor::ApplyConfig() config_stamp=" << config_stamp.value;

  TRACE_DURATION("gfx", "flatland::DisplayCompositor::ApplyConfig");
  auto result = display_coordinator_.ApplyConfig(config_stamp);
  if (result.is_error()) {
    return result.take_error();
  }

  last_committed_config_stamp_ = config_stamp;
  RecordPendingConfig(config_stamp, frame_number, trace_flow_id, std::move(rendered_displays));
  return zx::ok(config_stamp);
}

std::optional<display::WireConfigStamp> DisplayCompositor::PerformGpuComposition(
    const uint64_t frame_number, const uint64_t trace_flow_id,
    const zx::time_monotonic presentation_time, std::span<const RenderData> render_data_list,
    std::vector<zx::event> release_fences, std::vector<zx::counter> release_counters,
    std::vector<zx::counter> present_fences, scheduling::FramePresentedCallback callback,
    OmittedLayerTracker::ReasonCounts* out_omitted_counts) {
  TRACE_DURATION("gfx", "flatland::DisplayCompositor::PerformGpuComposition");
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());

  if (render_data_list.empty()) {
    return std::nullopt;
  }

#ifndef NDEBUG
  for (size_t i = 0; i < render_data_list.size(); ++i) {
    for (size_t j = i + 1; j < render_data_list.size(); ++j) {
      FX_DCHECK(render_data_list[i].display_id != render_data_list[j].display_id)
          << "Duplicate display_id " << render_data_list[i].display_id.value()
          << " in render_data_list";
    }
  }
#endif

  // Disallow zero-damage render skipping while an earlier GPU render is in flight: reusing a
  // target with `kInvalidEventId` could scan out before Vulkan finishes writing it, and recording
  // a reused frame would let the next frame's release fences fire while Vulkan is still sampling
  // the earlier frame's client buffers.
  const bool allow_skip_render = !release_fence_manager_.HasInFlightGpuRender();

  struct PreparedDisplay {
    DisplayEngineData* display_engine_data = nullptr;
    bool render_in_protected = false;
    bool apply_color_conversion = false;
    std::vector<ResolvedLayer> tinted_layers;
    DisplayDamageTracker::FramePlan damage_plan;
  };

  utils::PmrStackArena<1024> arena;
  std::pmr::vector<PreparedDisplay> prepared_displays(arena.resource());
  prepared_displays.reserve(render_data_list.size());
  std::optional<size_t> last_rendered_display_index;

  auto reset_prepared_trackers = [&prepared_displays]() {
    for (PreparedDisplay& entry : prepared_displays) {
      if (!std::holds_alternative<DisplayDamageTracker::SkipRender>(entry.damage_plan)) {
        entry.display_engine_data->damage_tracker.Reset();
      }
    }
  };

  for (size_t i = 0; i < render_data_list.size(); ++i) {
    const auto& render_data = render_data_list[i];
    const auto display_engine_data_it = display_engine_data_map_.find(render_data.display_id);
    FX_DCHECK(display_engine_data_it != display_engine_data_map_.end());
    auto& display_engine_data = display_engine_data_it->second;

    // Clear any past CC state here, before applying GPU CC.
    if (display_engine_data.cc_state_machine.GpuRequiresDisplayClearing()) {
      TRACE_DURATION("gfx", "flatland::DisplayCompositor::PerformGpuComposition[cc]");
      display_coordinator_.SetDisplayColorConversion(
          render_data.display_id, kDefaultColorConversionOffsets,
          kDefaultColorConversionCoefficients, kDefaultColorConversionOffsets);
      // TODO(https://fxbug.dev/449801667): investigate whether making this call here can cause
      // problems when GPU composition fails. This is not a high priority issue, because we
      // generally rely on GPU composition succeeding.
      display_engine_data.cc_state_machine.DisplayCleared();
    }

    if (display_engine_data.vmo_count == 0) {
      FX_LOGS(WARNING) << "No VMOs were created when creating display "
                       << render_data.display_id.value() << ".";
      reset_prepared_trackers();
      return std::nullopt;
    }

    if (display_engine_data.layers.empty()) {
      FLATLAND_VERBOSE_LOG << "PerformGpuComposition() failed: no layers available for display "
                           << render_data.display_id.value();
      reset_prepared_trackers();
      return std::nullopt;
    }

    PreparedDisplay entry;
    entry.display_engine_data = &display_engine_data;
    entry.render_in_protected = renderer_->RequiresRenderInProtected(render_data.layers);
    entry.apply_color_conversion =
        display_engine_data.cc_state_machine.GetDataToApply().has_value();

    if (config_.tint_gpu_fallback_images) {
      entry.tinted_layers.assign(render_data.layers.begin(), render_data.layers.end());
      for (auto& layer : entry.tinted_layers) {
        layer.multiply_color[0] *= kGpuRenderingDebugColor[0];
        layer.multiply_color[1] *= kGpuRenderingDebugColor[1];
        layer.multiply_color[2] *= kGpuRenderingDebugColor[2];
        layer.multiply_color[3] *= kGpuRenderingDebugColor[3];
      }
    }

    const auto& render_targets = entry.render_in_protected
                                     ? display_engine_data.protected_render_targets
                                     : display_engine_data.render_targets;
    const uint32_t curr_vmo = display_engine_data.curr_vmo;
    FX_DCHECK(curr_vmo < render_targets.size()) << curr_vmo << "/" << render_targets.size();
    FX_DCHECK(curr_vmo < display_engine_data.frame_event_datas.size())
        << curr_vmo << "/" << display_engine_data.frame_event_datas.size();

    const std::span<const ResolvedLayer> layers =
        config_.tint_gpu_fallback_images ? std::span<const ResolvedLayer>(entry.tinted_layers)
                                         : render_data.layers;
    entry.damage_plan = display_engine_data.damage_tracker.PrepareGpuFrame({
        .vmo_count = display_engine_data.vmo_count,
        .curr_vmo = curr_vmo,
        .display_width = render_targets[curr_vmo].width,
        .display_height = render_targets[curr_vmo].height,
        .layers = layers,
        .render_in_protected = entry.render_in_protected,
        .apply_color_conversion = entry.apply_color_conversion,
        .color_conversion_version = color_conversion_version_,
        .has_debug_overlay = config_.enable_frame_counter_overlay,
        .allow_skip_render = allow_skip_render,
    });
    if (!std::holds_alternative<DisplayDamageTracker::SkipRender>(entry.damage_plan)) {
      last_rendered_display_index = i;
    }

    prepared_displays.push_back(std::move(entry));
  }

  // Create `render_finished_fence` lazily only when at least one display actually renders.
  // Attaching it to the last rendered display guarantees all earlier displays have finished.
  // TODO(https://fxbug.dev/42157678): we might want to reuse events, instead of creating a new one
  // every frame.
  zx::event render_finished_fence;
  if (last_rendered_display_index.has_value()) {
    render_finished_fence = utils::CreateEvent();
  }

  bool applied_display_mode = false;
  for (size_t i = 0; i < render_data_list.size(); ++i) {
    const auto& render_data = render_data_list[i];
    PreparedDisplay& prepared = prepared_displays[i];
    DisplayEngineData& display_engine_data = *prepared.display_engine_data;

    const auto& render_targets = prepared.render_in_protected
                                     ? display_engine_data.protected_render_targets
                                     : display_engine_data.render_targets;
    const uint32_t render_target_tiling_type =
        prepared.render_in_protected ? display_engine_data.protected_render_target_tiling_type
                                     : display_engine_data.render_target_tiling_type;
    const uint32_t curr_vmo = display_engine_data.curr_vmo;
    FX_DCHECK(curr_vmo < render_targets.size()) << curr_vmo << "/" << render_targets.size();
    FX_DCHECK(curr_vmo < display_engine_data.frame_event_datas.size())
        << curr_vmo << "/" << display_engine_data.frame_event_datas.size();

    const std::span<const ResolvedLayer> layers =
        config_.tint_gpu_fallback_images ? std::span<const ResolvedLayer>(prepared.tinted_layers)
                                         : render_data.layers;

    const DisplayDamageTracker::FramePlan& damage_plan = prepared.damage_plan;

    const bool is_last_rendered_display =
        last_rendered_display_index.has_value() && i == *last_rendered_display_index;
    uint32_t target_vmo = curr_vmo;
    display::EventId wait_id = display::kInvalidEventId;

    if (const auto* skip = std::get_if<DisplayDamageTracker::SkipRender>(&damage_plan)) {
      TRACE_INSTANT("gfx", "flatland::DisplayCompositor::SkipGpuRenderZeroDamage",
                    TRACE_SCOPE_THREAD);
      target_vmo = skip->reuse_vmo;
      // The coordinator cleared `frame_event_datas[target_vmo].wait_event` when the prior GPU
      // frame finished, and `allow_skip_render` guarantees no GPU render is still in flight. Pass
      // `kInvalidEventId` so the coordinator does not wait forever on an unsignaled event.
      wait_id = display::kInvalidEventId;
    } else {
      display_engine_data.curr_vmo =
          (display_engine_data.curr_vmo + 1) % display_engine_data.vmo_count;
      auto& event_data = display_engine_data.frame_event_datas[target_vmo];
      event_data.wait_event.signal(ZX_EVENT_SIGNALED, 0);

      std::array<zx::event, 2> render_fences;
      size_t num_render_fences = 1;
      render_fences[0] = std::move(event_data.wait_event);
      if (is_last_rendered_display) {
        render_fences[num_render_fences++] = std::move(render_finished_fence);
      }

      OmittedLayerTracker::ReasonCounts display_omitted_counts{};
      Renderer::RenderArgs render_args{
          .release_fences = std::span<zx::event>(render_fences.data(), num_render_fences),
          .apply_color_conversion = prepared.apply_color_conversion,
          .omitted_layer_counts = &display_omitted_counts,
      };
      if (const auto* partial = std::get_if<DisplayDamageTracker::PartialDamage>(&damage_plan)) {
        render_args.damage_rects = partial->damage_rects;
      }
      if (config_.enable_frame_counter_overlay) {
        render_args.display_frame_number = frame_number;
      }
      renderer_->Render(render_targets[target_vmo], layers, render_args);

      bool any_omitted = false;
      for (size_t r = 0; r < display_omitted_counts.size(); ++r) {
        if (display_omitted_counts[r] > 0) {
          any_omitted = true;
        }
        if (out_omitted_counts != nullptr) {
          (*out_omitted_counts)[r] += display_omitted_counts[r];
        }
      }
      if (any_omitted) {
        // An omitted layer means the render target does not match the full scene; invalidate so
        // subsequent frames re-render cleanly once the layer recovers.
        display_engine_data.damage_tracker.Reset();
      } else {
        display_engine_data.damage_tracker.OnGpuFrameRendered(target_vmo);
      }

      event_data.wait_event = std::move(render_args.release_fences[0]);
      if (is_last_rendered_display) {
        render_finished_fence = std::move(render_args.release_fences[1]);
      }
      wait_id = event_data.wait_id;
    }

    const auto& render_target = render_targets[target_vmo];
    const display::LayerId layer_id = display_engine_data.layers[0];
    SetDisplayLayers(render_data.display_id, std::span<const display::LayerId>{&layer_id, 1});

    ResolvedLayer gpu_layer = {
        .geometry =
            SrcToDest(types::RectangleF({.x = 0,
                                         .y = 0,
                                         .width = static_cast<float>(render_target.width),
                                         .height = static_cast<float>(render_target.height)}),
                      types::RectangleF({.x = 0,
                                         .y = 0,
                                         .width = static_cast<float>(render_target.width),
                                         .height = static_cast<float>(render_target.height)}),
                      types::RotateFlip::kIdentity()),
        .multiply_color = {1.f, 1.f, 1.f, 1.f},
        .content = ResolvedLayer::ImageContent{
            .image_id = render_target.identifier,
            .width = render_target.width,
            .height = render_target.height,
        },
    };

    ApplyLayerImage(layer_id, gpu_layer, render_target_tiling_type, wait_id);

    if (MaybeSetPendingDisplayMode(render_data.display_id)) {
      applied_display_mode = true;
    }
  }

  std::vector<display::DisplayId> rendered_displays;
  rendered_displays.reserve(render_data_list.size());
  for (const auto& data : render_data_list) {
    rendered_displays.push_back(data.display_id);
  }

  auto result = ApplyConfig(frame_number, trace_flow_id, std::move(rendered_displays));
  if (result.is_error()) {
    FX_LOGS(ERROR) << "Both display hardware composition and GPU rendering have failed: "
                   << result.status_string();
    for (PreparedDisplay& entry : prepared_displays) {
      entry.display_engine_data->damage_tracker.Reset();
    }
    return std::nullopt;
  }

  if (applied_display_mode) {
    // We set one or more display modes, and they passed `ApplyConfig()` so we won't need to apply
    // them again.
    ClearAllPendingDisplayModes(render_data_list);
  }
  for (const auto& data : render_data_list) {
    display_engine_data_map_.at(data.display_id).has_direct_scanout_content = false;
  }

  if (last_rendered_display_index.has_value()) {
    FX_DCHECK(render_finished_fence);
    release_fence_manager_.OnGpuCompositedFrame(
        frame_number, std::move(render_finished_fence), std::move(release_fences),
        std::move(release_counters), std::move(present_fences), std::move(callback));
  } else {
    FX_DCHECK(!render_finished_fence);
    FX_DCHECK(!release_fence_manager_.HasInFlightGpuRender());
    release_fence_manager_.OnReusedGpuFrame(frame_number, std::move(release_fences),
                                            std::move(release_counters), std::move(present_fences),
                                            std::move(callback));
  }
  return result.value();
}

DisplayCompositor::RenderFrameResult DisplayCompositor::RenderFrame(
    const uint64_t frame_number, const zx::time_monotonic presentation_time,
    std::span<const RenderData> render_data_list, std::vector<zx::event> release_fences,
    std::vector<zx::counter> release_counters, std::vector<zx::counter> present_fences,
    scheduling::FramePresentedCallback callback, RenderFrameTestArgs test_args) {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());
  TRACE_DURATION("gfx", "flatland::DisplayCompositor::RenderFrame");
#ifndef NDEBUG
  for (size_t i = 0; i < render_data_list.size(); ++i) {
    for (size_t j = i + 1; j < render_data_list.size(); ++j) {
      FX_DCHECK(render_data_list[i].display_id != render_data_list[j].display_id)
          << "Duplicate display_id " << render_data_list[i].display_id.value()
          << " in render_data_list";
    }
  }
#endif

  // Reset wait accumulators at the entry of the frame. Clearing accumulators here ensures
  // accurate per-frame stats gathering despite prior off-frame
  // `PrepareRenderablesForGpuComposition()` calls (e.g. from screen capture or screenshots)
  // or prior failed `RenderFrame()` attempts. An explicit frame boundary reset remains
  // necessary even if frame display and screen capture are unified in the future.
  image_importer_->BeginFrame();

  if (last_frame_number_) {
    FX_CHECK(frame_number > *last_frame_number_);
  }
  last_frame_number_ = frame_number;

  const uint64_t trace_flow_id = TRACE_CATEGORY_ENABLED("gfx") ? TRACE_NONCE() : 0;
  if (trace_flow_id) {
    TRACE_FLOW_BEGIN("gfx", "render_frame_to_vsync", trace_flow_id);
  }

  // Drop layers whose image was released by `ReleaseImageImmediately2()` before choosing between
  // direct-to-display and GPU composition so a released image neither forces GPU fallback nor
  // makes the frame wait on its imports. One read at the start of the frame suffices; see the
  // class comment on `EngineImageImporter` (image_import/DESIGN.md#frame,
  // image_import/DESIGN.md#trusted-on-main).
  uint64_t dropped_released_layers = 0;
  bool any_released = false;
  size_t total_layer_count = 0;
  for (const auto& data : render_data_list) {
    total_layer_count += data.layers.size();
    for (const auto& layer : data.layers) {
      if (IsReleasedImageLayer(layer)) {
        any_released = true;
      }
    }
  }

  std::vector<std::vector<ResolvedLayer>> filtered_layer_storage;
  std::vector<RenderData> active_render_data_storage;
  if (any_released) {
    filtered_layer_storage.reserve(render_data_list.size());
    active_render_data_storage.reserve(render_data_list.size());
    for (const auto& data : render_data_list) {
      std::vector<ResolvedLayer> kept;
      kept.reserve(data.layers.size());
      for (const auto& layer : data.layers) {
        if (IsReleasedImageLayer(layer)) {
          ++dropped_released_layers;
          continue;
        }
        kept.push_back(layer);
      }
      filtered_layer_storage.push_back(std::move(kept));
      active_render_data_storage.push_back(RenderData{
          .display_id = data.display_id,
          .layers = filtered_layer_storage.back(),
      });
    }
  }
  TRACE_COUNTER("gfx", "Scenic dropped released layers", 0, "count",
                TA_UINT64(dropped_released_layers));

  const std::span<const RenderData> active_render_data =
      any_released ? std::span<const RenderData>(active_render_data_storage) : render_data_list;

  // `RenderFrame()` is the single per-frame deduplication point: the importer's frame methods
  // require unique images so per-image checks and `FrameReport` usage counters run at most once
  // per image (image_import/DESIGN.md#frame).
  utils::PmrStackArena<8192> arena;
  std::pmr::vector<ImportedImage*> raw_images(arena.resource());
  raw_images.reserve(total_layer_count);
  for (const auto& data : active_render_data) {
    for (const auto& layer : data.layers) {
      if (const auto* img = std::get_if<ResolvedLayer::ImageContent>(&layer.content)) {
        raw_images.push_back(img->image);
      }
    }
  }
  std::pmr::vector<ImportedImage*> unique_images(arena.resource());
  DeduplicateImages(raw_images, unique_images);

  zx::duration vsync_interval{0};
  if (!active_render_data.empty()) {
    if (auto it = display_engine_data_map_.find(active_render_data.front().display_id);
        it != display_engine_data_map_.end() && it->second.vsync_timing) {
      vsync_interval = it->second.vsync_timing->vsync_interval();
    }
  }

  // Determine whether to attempt direct-to-display scanout. Note that
  // `enable_frame_counter_overlay` requires GPU composition because `escher::DebugFont`
  // blits the overlay directly into the displayed framebuffer.
  const bool should_try_direct_to_display = image_importer_->SupportsDirectToDisplay() &&
                                            !test_args.force_gpu_composition &&
                                            !config_.enable_frame_counter_overlay;
  FrameOutcome outcome = FrameOutcome::kGpuForced;
  if (should_try_direct_to_display) {
    const DirectToDisplayResult d2d_result =
        TryDirectToDisplay(active_render_data, unique_images, frame_number, trace_flow_id);
    outcome = d2d_result.outcome;
    if (outcome == FrameOutcome::kDirect) {
      for (const auto& data : active_render_data) {
        if (auto it = display_engine_data_map_.find(data.display_id);
            it != display_engine_data_map_.end()) {
          it->second.damage_tracker.Reset();
        }
        const int32_t num_render_data = static_cast<int32_t>(data.layers.size());
        const uint64_t display_id = data.display_id.value();
        TRACE_COUNTER("gfx", "Scenic D2D images", display_id, "count", TA_INT32(num_render_data));
        TRACE_COUNTER("gfx", "Scenic GPU images", display_id, "count", TA_INT32(0));
      }

      omitted_layer_tracker_.RecordCleanFrame();
      image_importer_->OnFrameCommitted(FrameReport{
          .outcome = FrameOutcome::kDirect,
          .images = unique_images,
          .config_stamp = d2d_result.config_stamp,
          .target_presentation_time = presentation_time,
          .vsync_interval = vsync_interval,
      });

      for (const auto& data : active_render_data) {
        display_engine_data_map_.at(data.display_id).cc_state_machine.SetApplyConfigSucceeded();
      }
      release_fence_manager_.OnDirectScanoutFrame(frame_number, std::move(release_fences),
                                                  std::move(release_counters),
                                                  std::move(present_fences), std::move(callback));
      return RenderFrameResult::kDirectToDisplay;
    }
  }

  image_importer_->PrepareForGpuComposition(unique_images);

  OmittedLayerTracker::ReasonCounts omitted_counts{};
  if (const auto config_stamp =
          PerformGpuComposition(frame_number, trace_flow_id, presentation_time, active_render_data,
                                std::move(release_fences), std::move(release_counters),
                                std::move(present_fences), std::move(callback), &omitted_counts)) {
    for (const auto& data : active_render_data) {
      const int32_t num_render_data = static_cast<int32_t>(data.layers.size());
      const uint64_t display_id = data.display_id.value();
      TRACE_COUNTER("gfx", "Scenic D2D images", display_id, "count", TA_INT32(0));
      TRACE_COUNTER("gfx", "Scenic GPU images", display_id, "count", TA_INT32(num_render_data));
    }

    omitted_layer_tracker_.RecordFrame(omitted_counts,
                                       zx::time_monotonic(async_now(main_dispatcher_)));
    image_importer_->OnFrameCommitted(FrameReport{
        .outcome = outcome,
        .images = unique_images,
        .config_stamp = *config_stamp,
        .target_presentation_time = presentation_time,
        .vsync_interval = vsync_interval,
    });
    return RenderFrameResult::kGpuComposition;
  }

  for (const auto& data : active_render_data) {
    const uint64_t display_id = data.display_id.value();
    TRACE_COUNTER("gfx", "Scenic D2D images", display_id, "count", TA_INT32(0));
    TRACE_COUNTER("gfx", "Scenic GPU images", display_id, "count", TA_INT32(0));
  }

  if (trace_flow_id) {
    TRACE_FLOW_END("gfx", "render_frame_to_vsync", trace_flow_id);
  }
  TRACE_FLOW_END("gfx", "scenic_frame", frame_number);
  return RenderFrameResult::kFailure;
}

void DisplayCompositor::SkipFrame(uint64_t frame_number, std::vector<zx::event> release_fences,
                                  std::vector<zx::counter> release_counters,
                                  std::vector<zx::counter> present_fences,
                                  scheduling::FramePresentedCallback callback) {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());
  TRACE_DURATION("gfx", "flatland::DisplayCompositor::SkipFrame", "frame_number", frame_number);
  if (last_frame_number_) {
    FX_CHECK(frame_number > *last_frame_number_);
  }
  last_frame_number_ = frame_number;
  release_fence_manager_.OnSkippedFrame(frame_number, std::move(release_fences),
                                        std::move(release_counters), std::move(present_fences),
                                        std::move(callback));
}

DisplayCompositor::DirectToDisplayResult DisplayCompositor::TryDirectToDisplay(
    std::span<const RenderData> render_data_list, std::span<ImportedImage* const> unique_images,
    uint64_t frame_number, uint64_t trace_flow_id) {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());
  FX_DCHECK(image_importer_->SupportsDirectToDisplay());
  TRACE_DURATION("gfx", "flatland::DisplayCompositor::TryDirectToDisplay");

  // Check every display's hardware layer capacity before touching coordinator draft state or
  // waiting on display imports (image_import/DESIGN.md#frame).
  // TODO(https://fxbug.dev/42157429): just because one display exceeds its hardware layer limit,
  // that doesn't mean that all displays need to use GPU-composition. Some day we might want to use
  // GPU-composition for some client images, and direct-scanout for others.
  for (const auto& data : render_data_list) {
    const uint32_t num_layers = static_cast<uint32_t>(data.layers.size());
    const DisplayEngineData& display_engine_data = display_engine_data_map_.at(data.display_id);
    // If the display doesn't support any layers, we cannot composite anything to it,
    // not even an empty scene or GPU fallback image.
    if (display_engine_data.max_layer_count == 0) {
      TRACE_INSTANT("gfx", "scenic_d2d_failed: no hardware layers available", TRACE_SCOPE_THREAD);
      FLATLAND_VERBOSE_LOG << "TryDirectToDisplay() failed: display " << data.display_id.value()
                           << " supports 0 layers.";
      return {.outcome = FrameOutcome::kTooManyLayers};
    }
    // Proactively fallback to GPU composition if the number of layers exceeds the hardware limit.
    if (num_layers > display_engine_data.max_layer_count) {
      TRACE_INSTANT("gfx", "scenic_d2d_failed: too few hardware layers available",
                    TRACE_SCOPE_THREAD);
      FLATLAND_VERBOSE_LOG << "TryDirectToDisplay() falling back to GPU: requested layers ("
                           << num_layers << ") exceeds limit ("
                           << display_engine_data.max_layer_count << ") for display "
                           << data.display_id.value();
      return {.outcome = FrameOutcome::kTooManyLayers};
    }
    // Since we map 1 image to 1 layer, if there are more images than layers available for
    // the given display, then they cannot be directly composited to the display in hardware.
    if (num_layers > 0 && display_engine_data.layers.size() < num_layers) {
      TRACE_INSTANT("gfx", "scenic_d2d_failed: insufficient layers available", TRACE_SCOPE_THREAD);
      FLATLAND_VERBOSE_LOG << "TryDirectToDisplay() failed: insufficient layers available.";
      return {.outcome = FrameOutcome::kTooManyLayers};
    }
  }

  // Reject GPU-only or failed display images before running layout validation or waiting on
  // imports.
  const FrameOutcome state_check = image_importer_->CheckDisplayStates(unique_images);
  if (state_check != FrameOutcome::kDirect) {
    TRACE_INSTANT("gfx", "scenic_d2d_failed: image not imported for direct-display",
                  TRACE_SCOPE_THREAD);
    return {.outcome = state_check};
  }

  // Stage layout state without binding images so `CoordinatorProxy::ValidateDraftLayout()` can
  // reject unsupported layouts before waiting for display imports.
  bool applied_display_mode = false;
  for (const auto& data : render_data_list) {
    const display::DisplayId& display_id = data.display_id;
    DisplayEngineData& display_engine_data = display_engine_data_map_.at(display_id);
    const uint32_t num_layers = static_cast<uint32_t>(data.layers.size());
    if (num_layers == 0) {
      SetEmptySceneDisplayLayers(display_id, display_engine_data);
    } else {
      SetDisplayLayers(display_id, std::span<const display::LayerId>{
                                       display_engine_data.layers.data(), num_layers});
      for (uint32_t i = 0; i < num_layers; ++i) {
        const auto& layer = data.layers[i];
        if (const auto* image = std::get_if<ResolvedLayer::ImageContent>(&layer.content)) {
          FX_CHECK(image->image != nullptr);
          FX_CHECK(image->image->collection() != nullptr);
          StageLayerPrimaryLayout(display_engine_data.layers[i], layer,
                                  image->image->collection()->tiling_type());
        } else {
          const auto& solid_color = std::get<ResolvedLayer::SolidColorContent>(layer.content);
          const std::array<float, 4> final_color = {
              solid_color.color[0] * layer.multiply_color[0],
              solid_color.color[1] * layer.multiply_color[1],
              solid_color.color[2] * layer.multiply_color[2],
              solid_color.color[3] * layer.multiply_color[3],
          };
          ApplyLayerColor(display_engine_data.layers[i], layer.geometry, final_color,
                          layer.blend_mode);
        }
      }
    }

    if (const auto cc_data = display_engine_data.cc_state_machine.GetDataToApply()) {
      display_coordinator_.SetDisplayColorConversion(display_id, cc_data->preoffsets,
                                                     cc_data->coefficients, cc_data->postoffsets);
    }

    if (MaybeSetPendingDisplayMode(display_id)) {
      applied_display_mode = true;
    }
  }

  if (display_coordinator_.ValidateDraftLayout().is_error()) {
    return {.outcome = FrameOutcome::kConfigRejected};
  }

  const FrameOutcome import_outcome = image_importer_->PrepareForDirectToDisplay(unique_images);
  if (import_outcome != FrameOutcome::kDirect) {
    display_coordinator_.DiscardValidatedLayout();
    TRACE_INSTANT("gfx", "scenic_d2d_failed: image not imported for direct-display",
                  TRACE_SCOPE_THREAD);
    return {.outcome = import_outcome};
  }

  for (const auto& data : render_data_list) {
    DisplayEngineData& display_engine_data = display_engine_data_map_.at(data.display_id);
    for (size_t i = 0; i < data.layers.size(); ++i) {
      if (const auto* image = std::get_if<ResolvedLayer::ImageContent>(&data.layers[i].content)) {
        display_coordinator_.SetLayerImage(display_engine_data.layers[i],
                                           display::ImageId(image->image->id()),
                                           /*wait_event_id=*/display::kInvalidEventId);
      }
    }
  }

  const display::WireConfigStamp config_stamp = NextConfigStamp();
  FLATLAND_VERBOSE_LOG << "DisplayCompositor::TryDirectToDisplay() config_stamp="
                       << config_stamp.value;
  {
    // Match `ApplyConfig()`'s slice name so trace processors still find the `Display::CommitConfig`
    // flow initiated inside `CommitValidatedConfig()`.
    TRACE_DURATION("gfx", "flatland::DisplayCompositor::ApplyConfig");
    display_coordinator_.CommitValidatedConfig(config_stamp);
  }
  last_committed_config_stamp_ = config_stamp;

  std::vector<display::DisplayId> rendered_displays;
  rendered_displays.reserve(render_data_list.size());
  for (const auto& data : render_data_list) {
    rendered_displays.push_back(data.display_id);
    display_engine_data_map_.at(data.display_id).has_direct_scanout_content =
        std::ranges::any_of(data.layers, [](const ResolvedLayer& layer) {
          return std::holds_alternative<ResolvedLayer::ImageContent>(layer.content);
        });
  }
  RecordPendingConfig(config_stamp, frame_number, trace_flow_id, std::move(rendered_displays));

  if (applied_display_mode) {
    // We set one or more display modes, and they passed `ValidateDraftLayout()` so we won't need
    // to apply them again.
    ClearAllPendingDisplayModes(render_data_list);
  }
  return {.outcome = FrameOutcome::kDirect, .config_stamp = config_stamp};
}

void DisplayCompositor::OnConfigLatched(display::DisplayId display_id, zx::time_monotonic timestamp,
                                        display::WireConfigStamp latched_config_stamp) {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());
  // TODO(https://fxbug.dev/589034720): Rename trace slice to
  // "Flatland::DisplayCompositor::OnConfigLatched" after updating
  // screen_on_latency and input-to-photon trace processors.
  TRACE_DURATION("gfx", "Flatland::DisplayCompositor::OnVsync");

  auto display_it = display_engine_data_map_.find(display_id);
  if (display_it == display_engine_data_map_.end() && !display_engine_data_map_.empty()) {
    FLATLAND_VERBOSE_LOG << "DisplayCompositor::OnConfigLatched() ignoring unknown display_id="
                         << display_id.value();
    return;
  }

  // Reject invalid or uncommitted future stamps.
  if (latched_config_stamp.value == fuchsia_hardware_display::wire::kInvalidConfigStampValue ||
      latched_config_stamp.value > last_committed_config_stamp_.value) {
    if (IsDisplayDark(display_id)) {
      FX_LOGS(INFO) << "DisplayCompositor::OnConfigLatched() config_stamp="
                    << latched_config_stamp.value
                    << "  ... skipping: stamp received while display is dark";
    } else {
      FX_LOGS(ERROR) << "DisplayCompositor::OnConfigLatched() config_stamp="
                     << latched_config_stamp.value
                     << "  ... skipping: stamp was not generated by current DisplayCompositor";
    }
    return;
  }

  // Forward every validated latch before the repeated-stamp early return so `EngineImageImporter`
  // clears frame-blocked counters and undisplayed-frame deferrals (image_import/DESIGN.md#frame).
  // TODO(https://fxbug.dev/594860215): this is deferred until after all `TRACE_FLOW_END` calls
  // due to a Perfetto bug that associates the flow with the most recently started slice (even if
  // that slice has ended), which would break FPS trace metrics.
  auto notify_importer = fit::defer([this, latched_config_stamp] {
    image_importer_->OnDisplayConfigLatched(latched_config_stamp);
  });

  // `OnConfigLatched()` may repeat a client stamp (e.g. after a re-submit or ownership regain) or
  // deliver an older stamp late after power-off. Early exit so `last_presented_config_stamp`
  // advances monotonically.
  if (display_it != display_engine_data_map_.end() &&
      display_it->second.last_presented_config_stamp.has_value() &&
      latched_config_stamp.value <= display_it->second.last_presented_config_stamp->value) {
    return;
  }

  FLATLAND_VERBOSE_LOG << "DisplayCompositor::OnConfigLatched() display_id=" << display_id.value()
                       << " config_stamp=" << latched_config_stamp.value
                       << " timestamp=" << timestamp.get();

  RetirePendingConfigsForDisplay(display_id, timestamp, latched_config_stamp);
  if (display_it != display_engine_data_map_.end()) {
    display_it->second.last_presented_config_stamp = latched_config_stamp;
  }
}

DisplayCompositor::FrameEventData DisplayCompositor::NewFrameEventData() {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());
  FrameEventData result;
  {  // The DC waits on this to be signaled by the renderer.
    const auto status = zx::event::create(0, &result.wait_event);
    FX_DCHECK(status == ZX_OK);
  }
  result.wait_id = display_coordinator_.ImportEvent(result.wait_event);
  FX_DCHECK(result.wait_id != display::kInvalidEventId);
  return result;
}

fpromise::promise<> DisplayCompositor::AddDisplay(
    display::Display* display, const DisplayInfo info, const uint32_t num_render_targets,
    fuchsia_sysmem2::BufferCollectionInfo* out_collection_info) {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());
  FX_CHECK(display);
  TRACE_DURATION_BEGIN("gfx", "Flatland::DisplayCompositor::AddDisplay");

  FLATLAND_VERBOSE_LOG << "DisplayCompositor::AddDisplay(): display_id="
                       << display->display_id().value() << "  size=" << info.dimensions.x << "x"
                       << info.dimensions.y << "  num_render_targets=" << num_render_targets;

  // Grab the best pixel format that the renderer prefers given the list of available formats on
  // the display.
  FX_DCHECK(!info.formats.empty());
  const auto pixel_format = renderer_->ChoosePreferredRenderTargetFormat(info.formats);

  const fuchsia_math::SizeU size = {{.width = info.dimensions.x, .height = info.dimensions.y}};
  FX_DCHECK(size.width() > 0 && size.height() > 0)
      << "Invalid display size: " << size.width() << "x" << size.height();

  const display::DisplayId& display_id = display->display_id();
  FX_DCHECK(!display_engine_data_map_.contains(display_id))
      << "DisplayCompositor::AddDisplay(): display already exists: " << display_id.value();

  const uint64_t add_generation = next_display_add_generation_++;
  DisplayEngineData& display_engine_data = display_engine_data_map_[display_id];
  display_engine_data.add_generation = add_generation;
  display_engine_data.max_layer_count = info.max_layer_count;
  display_engine_data.vsync_timing = display->vsync_timing();
  display_engine_data.display = display->GetWeakPtr();
  if (color_conversion_data_.has_value()) {
    display_engine_data.cc_state_machine.SetData(*color_conversion_data_);
  }

  // Used to set mode before the next committed configuration (`CommitValidatedConfig()` /
  // `ApplyConfig()`).
  display_engine_data.updated_display_mode.emplace(display->mode());

  // Prepare the black layer to render an empty scene to the display. Its color config is set each
  // time it is shown, by `SetEmptySceneDisplayLayers()`.
  display_engine_data.empty_scene_layer = display_coordinator_.CreateLayer();
  display_engine_data.empty_scene_destination =
      display::Rectangle({.x = 0,
                          .y = 0,
                          .width = static_cast<int32_t>(size.width()),
                          .height = static_cast<int32_t>(size.height())});

  // When we add in a new display, we create a couple of layers for that display upfront to be
  // used when we directly composite render data in hardware via the display coordinator.
  // TODO(https://fxbug.dev/42157936): per-display layer lists are probably a bad idea; this
  // approach doesn't reflect the constraints of the underlying display hardware.
  for (uint32_t i = 0; i < display->max_layer_count(); i++) {
    display_engine_data.layers.push_back(display_coordinator_.CreateLayer());
  }

  display_engine_data.config_latched_callback_id = display->AddConfigLatchedCallback(
      [weak_ref = weak_from_this()](display::DisplayId display_id, zx::time_monotonic timestamp,
                                    display::WireConfigStamp latched_config_stamp) {
        if (auto ref = weak_ref.lock()) {
          ref->OnConfigLatched(display_id, timestamp, latched_config_stamp);
        }
      });

  // Exit early if there are no vmos to create.
  if (num_render_targets == 0) {
    return fpromise::make_ok_promise();
  }

  // Allocate render target buffers (`out_collection_info` is populated when non-null).
  fpromise::promise<> render_targets_promise =
      AllocateDisplayRenderTargets(
          /*use_protected_memory=*/false, num_render_targets, size, pixel_format,
          out_collection_info)
          .and_then([weak_ref = weak_from_this(), display_id, add_generation,
                     num_render_targets](AllocatedRenderTargets& allocated) mutable {
            auto ref = weak_ref.lock();
            if (!ref) {
              return;
            }
            auto it = ref->display_engine_data_map_.find(display_id);
            if (it == ref->display_engine_data_map_.end() ||
                it->second.add_generation != add_generation) {
              ref->ReleaseRenderTargets(allocated.targets);
              return;
            }
            DisplayEngineData& data = it->second;
            data.render_targets = std::move(allocated.targets);
            data.render_target_tiling_type = allocated.tiling_type;
            for (uint32_t i = 0; i < num_render_targets; i++) {
              data.frame_event_datas.push_back(ref->NewFrameEventData());
            }
            data.vmo_count = num_render_targets;
            data.curr_vmo = 0;
          });

  // Create another set of tokens and allocate a protected render target. Protected memory buffer
  // pool is usually limited, so it is better for Scenic to preallocate to avoid being blocked by
  // running out of protected memory.
  if (renderer_->SupportsRenderInProtected()) {
    fpromise::promise<> protected_render_targets_promise =
        AllocateDisplayRenderTargets(
            /*use_protected_memory=*/true, num_render_targets, size, pixel_format)
            .and_then([weak_ref = weak_from_this(), display_id,
                       add_generation](AllocatedRenderTargets& allocated) mutable {
              auto ref = weak_ref.lock();
              if (!ref) {
                return;
              }
              auto it = ref->display_engine_data_map_.find(display_id);
              if (it == ref->display_engine_data_map_.end() ||
                  it->second.add_generation != add_generation) {
                ref->ReleaseRenderTargets(allocated.targets);
                return;
              }
              DisplayEngineData& data = it->second;
              data.protected_render_targets = std::move(allocated.targets);
              data.protected_render_target_tiling_type = allocated.tiling_type;
            });
    render_targets_promise =
        fpromise::join_promises(std::move(render_targets_promise),
                                std::move(protected_render_targets_promise))
            .and_then([](std::tuple<fpromise::result<>, fpromise::result<>>& results)
                          -> fpromise::result<> {
              if (auto& [result, protected_result] = results;
                  result.is_error() || protected_result.is_error()) {
                return fpromise::error();
              }
              return fpromise::ok();
            })
            .box();
  }

  return render_targets_promise.inspect([](const fpromise::result<>&) {
    TRACE_DURATION_END("gfx", "Flatland::DisplayCompositor::AddDisplay");
  });
}

void DisplayCompositor::ReleaseRenderTargets(
    const std::vector<allocation::ImageMetadata>& targets) {
  std::optional<allocation::GlobalBufferCollectionId> collection_id;
  for (const auto& target : targets) {
    display_coordinator_.ReleaseImage(display::ImageId(target.identifier));
    renderer_->ReleaseBufferImage(target.identifier);
    collection_id = target.collection_id;
  }
  if (collection_id.has_value()) {
    display_coordinator_.ReleaseBufferCollection(
        display::ToDisplayFidlBufferCollectionId(*collection_id));
    renderer_->ReleaseBufferCollection(*collection_id, BufferCollectionUsage::kRenderTarget);
  }
}

void DisplayCompositor::RemoveDisplay(display::DisplayId display_id) {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());
  auto it = display_engine_data_map_.find(display_id);
  if (it == display_engine_data_map_.end()) {
    return;
  }

  const zx::time_monotonic now(async_now(main_dispatcher_));
  RetirePendingConfigsForDisplay(display_id, now, /*up_to_stamp=*/std::nullopt);

  display_coordinator_.RemoveDisplay(display_id);

  DisplayEngineData& data = it->second;
  if (data.display && data.config_latched_callback_id.has_value()) {
    data.display->RemoveConfigLatchedCallback(*data.config_latched_callback_id);
  }
  if (data.empty_scene_layer != display::kInvalidLayerId) {
    display_coordinator_.DestroyLayer(data.empty_scene_layer);
  }
  for (const auto& layer_id : data.layers) {
    if (layer_id != display::kInvalidLayerId) {
      display_coordinator_.DestroyLayer(layer_id);
    }
  }
  for (const auto& event_data : data.frame_event_datas) {
    if (event_data.wait_id != display::kInvalidEventId) {
      display_coordinator_.ReleaseEvent(event_data.wait_id);
    }
  }
  ReleaseRenderTargets(data.render_targets);
  ReleaseRenderTargets(data.protected_render_targets);

  display_engine_data_map_.erase(it);

  const bool any_active_display = std::ranges::any_of(
      display_engine_data_map_, [](const auto& entry) { return !entry.second.is_dark; });
  if (!any_active_display) {
    for (const auto& entry : pending_apply_configs_) {
      if (entry.trace_flow_id) {
        TRACE_FLOW_END("gfx", "render_frame_to_vsync", entry.trace_flow_id);
      }
    }
    pending_apply_configs_.clear();
    release_fence_manager_.MarkAllFramesPresented(now);
  } else {
    const bool any_direct_scanout_active =
        std::ranges::any_of(display_engine_data_map_, [](const auto& entry) {
          return !entry.second.is_dark && entry.second.has_direct_scanout_content;
        });
    if (!any_direct_scanout_active) {
      release_fence_manager_.ClearDirectScanoutOnScreen(now);
    }
  }
}

void DisplayCompositor::SetColorConversionValues(const fidl::Array<float, 9>& coefficients,
                                                 const fidl::Array<float, 3>& preoffsets,
                                                 const fidl::Array<float, 3>& postoffsets) {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());

  color_conversion_data_ = ColorConversionData{
      .coefficients = utils::ReinterpretFidlArrayAsStdArray(coefficients),
      .preoffsets = utils::ReinterpretFidlArrayAsStdArray(preoffsets),
      .postoffsets = utils::ReinterpretFidlArrayAsStdArray(postoffsets),
  };
  for (auto& [_, data] : display_engine_data_map_) {
    data.cc_state_machine.SetData(*color_conversion_data_);
  }
  ++color_conversion_version_;

  renderer_->SetColorConversionValues(coefficients, preoffsets, postoffsets);
}

bool DisplayCompositor::SetMinimumRgb(const uint8_t minimum_rgb) {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());
  FX_DCHECK(display_coordinator_.is_valid());

  const auto result = display_coordinator_.raw().sync()->SetMinimumRgb(minimum_rgb);
  if (!result.ok()) {
    FX_LOGS(ERROR) << "SetMinimumRgb transport error: " << result.status_string();
    return false;
  }
  if (result->is_error()) {
    FX_LOGS(ERROR) << "SetMinimumRgb method error: " << zx_status_get_string(result->error_value());
    return false;
  }
  return true;
}

zx_status_t DisplayCompositor::SetDisplayPowerMode(
    const display::DisplayId display_id, const fuchsia_hardware_display_types::PowerMode mode) {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());
  TRACE_DURATION("gfx", "flatland::DisplayCompositor::SetDisplayPowerMode");

  auto it = display_engine_data_map_.find(display_id);
  if (it == display_engine_data_map_.end()) {
    FX_LOGS(WARNING) << "SetDisplayPowerMode: unknown display " << display_id.value();
    return ZX_ERR_NOT_FOUND;
  }
  DisplayEngineData& data = it->second;

  const auto result =
      display_coordinator_.raw().sync()->SetDisplayPowerMode(display_id.ToFidl(), mode);
  if (!result.ok()) {
    FX_LOGS(ERROR) << "SetDisplayPowerMode transport error: " << result.status_string();
    return ZX_ERR_INTERNAL;
  }
  if (result->is_error()) {
    FX_LOGS(ERROR) << "SetDisplayPowerMode method error: "
                   << zx_status_get_string(result->error_value());
    // The coordinator documents `ZX_ERR_NOT_FOUND` (it no longer has the display) and
    // `ZX_ERR_NOT_SUPPORTED` (the driver or hardware cannot do `mode`).
    const zx_status_t status = result->error_value();
    if (status == ZX_ERR_NOT_FOUND || status == ZX_ERR_NOT_SUPPORTED) {
      return status;
    }
    return ZX_ERR_INTERNAL;
  }

  // Only `kOff` darkens the panel and stops VSync events; the doze modes keep showing
  // an image (see `fuchsia.hardware.display.types/PowerMode`).
  const bool going_dark = (mode == fuchsia_hardware_display_types::PowerMode::kOff);
  if (going_dark == data.is_dark) {
    return ZX_OK;
  }
  data.is_dark = going_dark;
  if (!going_dark) {
    return ZX_OK;
  }
  data.has_direct_scanout_content = false;

  const zx::time_monotonic now(async_now(main_dispatcher_));
  const bool all_displays_dark = std::ranges::all_of(
      display_engine_data_map_, [](const auto& entry) { return entry.second.is_dark; });

  if (all_displays_dark) {
    // All displays are now dark: these configs will never be acknowledged by a vsync.
    for (const auto& entry : pending_apply_configs_) {
      if (entry.trace_flow_id) {
        TRACE_FLOW_END("gfx", "render_frame_to_vsync", entry.trace_flow_id);
      }
    }
    pending_apply_configs_.clear();
  } else {
    // Retire only `display_id` from pending configs so another active display's in-flight frames
    // and release fences are not disturbed.
    RetirePendingConfigsForDisplay(display_id, now, /*up_to_stamp=*/std::nullopt);
  }

  SetEmptySceneDisplayLayers(display_id, data);
  data.damage_tracker.Reset();
  const bool applied_display_mode = MaybeSetPendingDisplayMode(display_id);

  // Commit the black config directly without enqueueing `display_id` into
  // `pending_apply_configs_`, since a dark display will not emit a VSync for it and must not
  // head-of-line block another display if one later wakes while this display stays dark.
  const display::WireConfigStamp config_stamp = NextConfigStamp();
  auto apply_result = display_coordinator_.ApplyConfig(config_stamp);
  if (apply_result.is_error()) {
    // The power mode did change; the black config only affects what power-on shows.
    FX_LOGS(ERROR) << "DisplayCompositor::SetDisplayPowerMode() failed to commit the black config: "
                   << apply_result.status_string();
  } else {
    last_committed_config_stamp_ = config_stamp;
    data.last_presented_config_stamp = config_stamp;
    if (applied_display_mode) {
      data.updated_display_mode.reset();
    }
  }

  if (all_displays_dark) {
    release_fence_manager_.MarkAllFramesPresented(now);
  } else {
    const bool any_direct_scanout_active =
        std::ranges::any_of(display_engine_data_map_, [](const auto& entry) {
          return !entry.second.is_dark && entry.second.has_direct_scanout_content;
        });
    if (!any_direct_scanout_active) {
      release_fence_manager_.ClearDirectScanoutOnScreen(now);
    }
  }
  return ZX_OK;
}

bool DisplayCompositor::IsDisplayDark(const display::DisplayId display_id) const {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());
  const auto it = display_engine_data_map_.find(display_id);
  return it != display_engine_data_map_.end() && it->second.is_dark;
}

fpromise::promise<> DisplayCompositor::ImportRenderTargetImage(
    const allocation::ImageMetadata& metadata, const uint32_t tiling_type) {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());
  return renderer_->ImportBufferImage(metadata, BufferCollectionUsage::kRenderTarget)
      .or_else([] {
        FX_LOGS(ERROR) << "Renderer could not import render target image.";
        return fpromise::error();
      })
      .and_then([this, metadata, tiling_type]() -> fpromise::result<> {
        const auto image_extent = types::Extent2({
            .width = static_cast<int32_t>(metadata.width),
            .height = static_cast<int32_t>(metadata.height),
        });
        const display::WireBufferCollectionId display_collection_id =
            display::ToDisplayFidlBufferCollectionId(metadata.collection_id);
        zx::result<> result =
            display_coordinator_.ImportImage(image_extent, tiling_type, display_collection_id,
                                             metadata.vmo_index, metadata.identifier);
        if (result.is_error()) {
          FX_LOGS(ERROR) << "Display coordinator could not import render target image "
                         << metadata.identifier << ": " << result.status_string();
          renderer_->ReleaseBufferImage(metadata.identifier);
          return fpromise::error();
        }
        return fpromise::ok();
      });
}

fpromise::promise<DisplayCompositor::AllocatedRenderTargets>
DisplayCompositor::AllocateDisplayRenderTargets(
    const bool use_protected_memory, const uint32_t num_render_targets,
    const fuchsia_math::SizeU& size, const fuchsia_images2::PixelFormat pixel_format,
    fuchsia_sysmem2::BufferCollectionInfo* out_collection_info) {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());
  fidl::Arena arena;
  auto [client_end, server_end] = fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
  {
    fidl::OneWayStatus result = sysmem_allocator_->AllocateSharedCollection(
        fuchsia_sysmem2::wire::AllocatorAllocateSharedCollectionRequest::Builder(arena)
            .token_request(std::move(server_end))
            .Build());
    FX_DCHECK(result.ok()) << "status: " << result.status_string();
  }

  fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> compositor_token{std::move(client_end)};
  fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> renderer_token;
  fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> display_token;
  {
    std::array<zx_rights_t, 2> rights_attenuation_masks{ZX_RIGHT_SAME_RIGHTS, ZX_RIGHT_SAME_RIGHTS};
    const auto result =
        fidl::WireCall(compositor_token)
            ->DuplicateSync(
                fuchsia_sysmem2::wire::BufferCollectionTokenDuplicateSyncRequest::Builder(arena)
                    .rights_attenuation_masks(
                        fidl::VectorView<zx_rights_t>::FromExternal(rights_attenuation_masks))
                    .Build());
    FX_DCHECK(result.ok()) << "status: " << result.status_string();
    FX_DCHECK(result->has_tokens());
    FX_DCHECK(result->tokens().size() == 2);

    renderer_token = std::move(result->tokens()[0]);
    display_token = std::move(result->tokens()[1]);

    constexpr size_t kMaxSysmem1DebugNameLength = 64;
    auto set_debug_name = [&arena](
                              fidl::UnownedClientEnd<fuchsia_sysmem2::BufferCollectionToken> token,
                              const char* const name) {
      std::string client_name =
          std::format("AllocateDisplayRenderTargets {} {}", name, fsl::GetCurrentProcessName());
      if (client_name.size() > kMaxSysmem1DebugNameLength) {
        client_name.resize(kMaxSysmem1DebugNameLength);
      }
      auto result = fidl::WireCall(token)->SetDebugClientInfo(
          fuchsia_sysmem2::wire::NodeSetDebugClientInfoRequest::Builder(arena)
              .name(std::move(client_name))
              .id(fsl::GetCurrentProcessKoid())
              .Build());
      FX_DCHECK(result.ok()) << "set_info_status: " << result.status_string();
    };

    set_debug_name(renderer_token, "renderer_token");
    set_debug_name(display_token, "display_token");
  }

  const auto collection_id = allocation::GenerateUniqueBufferCollectionId();
  return renderer_
      ->ImportBufferCollection(collection_id, sysmem_allocator_, std::move(renderer_token),
                               BufferCollectionUsage::kRenderTarget,
                               std::optional<fuchsia_math::SizeU>(size))
      // TODO(https://fxbug.dev/502763366): Scenic assumes immortality of `DisplayCompositor`.
      .and_then([this, use_protected_memory, num_render_targets, size, pixel_format,
                 compositor_token = std::move(compositor_token),
                 display_token = std::move(display_token), collection_id,
                 out_collection_info]() mutable {
        const bool result = ImportBufferCollectionToDisplayCoordinator(
            collection_id, std::move(display_token),
            fuchsia_hardware_display_types::wire::ImageBufferUsage{
                .tiling_type = fuchsia_hardware_display_types::kImageTilingTypeLinear,
            });
        FX_DCHECK(result);

#ifdef CPU_ACCESSIBLE_VMO
        const bool make_cpu_accessible = true;
#else
        const bool make_cpu_accessible = false;
#endif

        fidl::SyncClient<fuchsia_sysmem2::BufferCollection> collection_ptr;
        if (make_cpu_accessible && !use_protected_memory) {
          auto [buffer_usage, memory_constraints] = GetUsageAndMemoryConstraintsForCpuWriteOften();
          collection_ptr = CreateBufferCollectionSyncPtrAndSetConstraints(
              sysmem_allocator_, std::move(compositor_token), num_render_targets, size.width(),
              size.height(), std::move(buffer_usage), pixel_format, std::move(memory_constraints));
        } else {
          fuchsia_sysmem2::BufferCollectionSetConstraintsRequest set_constraints_request;
          fuchsia_sysmem2::BufferCollectionConstraints constraints;
          constraints.min_buffer_count_for_camping(num_render_targets);
          fuchsia_sysmem2::BufferUsage usage;
          usage.none(fuchsia_sysmem2::kNoneUsage);
          constraints.usage(std::move(usage));
          if (use_protected_memory) {
            fuchsia_sysmem2::BufferMemoryConstraints bmc;
            bmc.secure_required(true);
            bmc.inaccessible_domain_supported(true);
            bmc.cpu_domain_supported(false);
            bmc.ram_domain_supported(false);
            constraints.buffer_memory_constraints(std::move(bmc));
          }

          {
            auto [client_end, server_end] =
                fidl::Endpoints<fuchsia_sysmem2::BufferCollection>::Create();
            fidl::Arena arena;
            fidl::OneWayStatus bind_result = sysmem_allocator_->BindSharedCollection(
                fuchsia_sysmem2::wire::AllocatorBindSharedCollectionRequest::Builder(arena)
                    .token(std::move(compositor_token))
                    .buffer_collection_request(std::move(server_end))
                    .Build());
            FX_DCHECK(bind_result.ok());
            collection_ptr.Bind(std::move(client_end));
          }

          fuchsia_sysmem2::NodeSetNameRequest set_name_request;
          set_name_request.priority(10u);
          set_name_request.name(use_protected_memory
                                    ? "FlatlandDisplayCompositorProtectedRenderTarget"
                                    : "FlatlandDisplayCompositorRenderTarget");
          auto set_name_result = collection_ptr->SetName(std::move(set_name_request));
          FX_DCHECK(set_name_result.is_ok());

          set_constraints_request.constraints(std::move(constraints));
          const auto status = collection_ptr->SetConstraints(std::move(set_constraints_request));
          FX_DCHECK(status.is_ok()) << "status: " << status.error_value().FormatDescription();
        }

        fuchsia_sysmem2::BufferCollectionInfo collection_info;
        {
          auto wait_result = collection_ptr->WaitForAllBuffersAllocated();
          FX_DCHECK(wait_result.is_ok())
              << "wait_result: " << wait_result.error_value().FormatDescription();
          collection_info = std::move(wait_result.value().buffer_collection_info().value());
        }

        {
          const auto status = collection_ptr->Release();
          FX_DCHECK(status.is_ok()) << "status: " << status.error_value().FormatDescription();
        }

        const uint32_t tiling_type =
            display::BufferCollectionPixelFormatToImageTilingType(collection_info.settings()
                                                                      .value()
                                                                      .image_format_constraints()
                                                                      .value()
                                                                      .pixel_format_modifier()
                                                                      .value());

        if (out_collection_info) {
          *out_collection_info = std::move(collection_info);
        }

        std::vector<fpromise::promise<allocation::ImageMetadata>> promises;
        promises.reserve(num_render_targets);
        for (uint32_t i = 0; i < num_render_targets; i++) {
          const allocation::ImageMetadata target = {
              .collection_id = collection_id,
              .identifier = allocation::GenerateUniqueImageId(),
              .vmo_index = i,
              .width = size.width(),
              .height = size.height(),
          };
          auto promise = ImportRenderTargetImage(target, tiling_type)
                             .and_then([target]() -> fpromise::result<allocation::ImageMetadata> {
                               return fpromise::ok(target);
                             });
          promises.push_back(std::move(promise));
        }
        return fpromise::join_promise_vector(std::move(promises))
            .and_then([tiling_type](
                          const std::vector<fpromise::result<allocation::ImageMetadata>>& results)
                          -> fpromise::result<AllocatedRenderTargets> {
              AllocatedRenderTargets allocated{.tiling_type = tiling_type};
              allocated.targets.reserve(results.size());
              for (const auto& result : results) {
                if (!result.is_ok()) {
                  FX_LOGS(ERROR) << "Failed to import render target image.";
                  return fpromise::error();
                }
                allocated.targets.push_back(result.value());
              }
              return fpromise::ok(std::move(allocated));
            });
      });
}

bool DisplayCompositor::ImportBufferCollectionToDisplayCoordinator(
    allocation::GlobalBufferCollectionId identifier,
    fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token,
    const fuchsia_hardware_display_types::wire::ImageBufferUsage& image_buffer_usage) {
  FX_DCHECK(main_dispatcher_ == async_get_default_dispatcher());
  return display::ImportBufferCollection(identifier, display_coordinator_.raw(), std::move(token),
                                         image_buffer_usage);
}

bool DisplayCompositor::MaybeSetPendingDisplayMode(const display::DisplayId& display_id) {
  auto it = display_engine_data_map_.find(display_id);
  if (it == display_engine_data_map_.end()) {
    FX_LOGS(WARNING) << "No display engine data found for display_id=" << display_id.value();
    return false;
  }
  auto& maybe_mode = it->second.updated_display_mode;
  if (!maybe_mode.has_value()) {
    return false;
  }
  display_coordinator_.SetDisplayMode(display_id, types::DisplayMode::From(maybe_mode.value()));
  return true;
}

void DisplayCompositor::ClearAllPendingDisplayModes(std::span<const RenderData> render_data_list) {
  for (const auto& render_data : render_data_list) {
    auto it = display_engine_data_map_.find(render_data.display_id);
    if (it == display_engine_data_map_.end()) {
      FX_LOGS(WARNING) << "No display engine data found for display_id="
                       << render_data.display_id.value();
      continue;
    }
    it->second.updated_display_mode.reset();
  }
}

}  // namespace flatland
