// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_FLATLAND_ENGINE_DISPLAY_DAMAGE_TRACKER_H_
#define SRC_UI_SCENIC_LIB_FLATLAND_ENGINE_DISPLAY_DAMAGE_TRACKER_H_

#include <array>
#include <cstdint>
#include <optional>
#include <span>
#include <variant>
#include <vector>

#include "src/ui/scenic/lib/allocation/id.h"
#include "src/ui/scenic/lib/flatland/flatland_types.h"
#include "src/ui/scenic/lib/types/blend_mode.h"
#include "src/ui/scenic/lib/types/rectangle.h"

namespace flatland {

namespace test {
class DisplayDamageTrackerTestPeer;
}  // namespace test

// Tracks per-display frame-to-frame layer diffs and per-render-target damage history for
// `DisplayCompositor` GPU composition. Not thread-safe; must be used from a single thread
// (Scenic's main thread).
//
// Each render target `RT[i]` in a display's `vmo_count`-buffer swapchain accumulates all
// screen-space frame damage since `RT[i]` was last rendered. When `RT[curr_vmo]` is selected,
// `PrepareGpuFrame()` returns one of three mutually exclusive `FramePlan` alternatives:
// - `SkipRender`: frame damage is empty and the previous GPU frame's render target (`reuse_vmo`)
//   is still clean and safe to reuse.
// - `FullDamage`: `RT[curr_vmo]` must be rendered full-frame (uninitialized, mode or color
//   conversion transition, debug overlay, full-screen damage, accumulated damage cap exceeded, or
//   a zero-damage frame when render skipping is disallowed or no clean reusable target exists).
// - `PartialDamage`: `damage_rects` is always non-empty and lists the screen-space rects that need
//   to be redrawn.
class DisplayDamageTracker {
 public:
  struct SkipRender {
    uint32_t reuse_vmo = 0;
  };

  struct FullDamage {};

  struct PartialDamage {
    // Always non-empty. Borrowed view into this tracker's per-target pending damage; valid only
    // until the next `PrepareGpuFrame()`, `OnGpuFrameRendered()`, or `Reset()` call on this
    // tracker.
    std::span<const types::Rectangle> damage_rects;
  };

  using FramePlan = std::variant<SkipRender, FullDamage, PartialDamage>;

  struct FrameArgs {
    // Number of render-target VMOs in the swapchain (`> 0`). Changing `vmo_count` resets all
    // per-target history.
    uint32_t vmo_count = 0;
    // Index of the candidate render target (`< vmo_count`).
    uint32_t curr_vmo = 0;
    // Positive display dimensions in pixels (`> 0` and `<= INT32_MAX`).
    uint32_t display_width = 0;
    uint32_t display_height = 0;
    // Scene layers to render; borrowed only for the duration of `PrepareGpuFrame()`.
    std::span<const ResolvedLayer> layers;
    bool render_in_protected = false;
    bool apply_color_conversion = false;
    // Monotonic version bumped on color-conversion parameter changes; ignored while
    // `apply_color_conversion` is false.
    uint64_t color_conversion_version = 0;
    // Forces full damage while true and on the frame transitioning back to false.
    bool has_debug_overlay = false;
    // Caller must set false while any prior GPU render is still in flight.
    bool allow_skip_render = true;
  };

  // Computes the GPU render plan for `args.curr_vmo` in an `args.vmo_count`-buffer swapchain.
  // Preconditions: `args.vmo_count > 0`, `args.curr_vmo < args.vmo_count`, and
  // `args.display_width`/`args.display_height` are in `[1, INT32_MAX]`.
  //
  // Two-phase contract: every call returning `FullDamage` or `PartialDamage` must be paired with
  // `OnGpuFrameRendered(args.curr_vmo)` (on success) or `Reset()` (on render failure or omitted
  // layers) before the next `PrepareGpuFrame()` call. Do not call `OnGpuFrameRendered()` after
  // `SkipRender`.
  FramePlan PrepareGpuFrame(const FrameArgs& args);

  // Marks `rendered_vmo` as freshly populated for the scene passed to the most recent non-skip
  // `PrepareGpuFrame()` call (clears `rendered_vmo`'s pending damage and records it as the last
  // GPU target). `rendered_vmo` must match the `curr_vmo` from that `PrepareGpuFrame()` call.
  void OnGpuFrameRendered(uint32_t rendered_vmo);

  // Resets all per-target history, previous-frame snapshots, and any pending render state (e.g.,
  // on direct-to-display scanout, display power-off, failed GPU composition, or omitted-layer
  // frames).
  void Reset();

 private:
  friend class test::DisplayDamageTrackerTestPeer;

  struct LayerSnapshot {
    LayerHandle layer_handle;
    SrcToDest geometry;
    std::array<float, 4> multiply_color = {1.f, 1.f, 1.f, 1.f};
    types::BlendMode blend_mode = types::BlendMode::kReplace();
    bool is_image = false;
    allocation::GlobalImageId image_id = allocation::kInvalidImageId;
    uint32_t image_width = 0;
    uint32_t image_height = 0;
    uint64_t content_serial = 0;
    std::array<float, 4> solid_color = {0.f, 0.f, 0.f, 0.f};
  };

  struct TargetState {
    bool initialized = false;
    bool full_damage = true;
    std::vector<types::Rectangle> pending_damage;
  };

  // Maps a source-image-space damage rectangle on `layer` into integer display-space pixel
  // coordinates clamped to `[0, display_width] x [0, display_height]`. Applies
  // `geometry.transform` (`types::RotateFlip`), clips to `geometry.src`, and expands in source
  // space by bilinear-filter padding when scaled or fractional and unconditionally by subsampled
  // YUV chroma padding (`>= 3` source texels) for chroma-subsampled YUV images. When
  // `geometry.src` has non-positive width or height, falls back to `ImageContent`'s
  // `(0, 0, width, height)`, or returns full clamped `geometry.dest` (even if `src_damage` would
  // otherwise be disjoint) when `layer.content` is non-image or has zero dimensions. Otherwise
  // returns an empty rect (`width == 0 || height == 0`) if `src_damage` does not intersect
  // `geometry.src` or the display.
  static types::Rectangle MapSourceDamageToDisplay(const ResolvedLayer& layer,
                                                   const types::Rectangle& src_damage,
                                                   uint32_t display_width, uint32_t display_height);

  static LayerSnapshot SnapshotLayer(const ResolvedLayer& layer);

  // Diffs `layers` against `prev_layers_`, clears and populates `*out_damage` with display-space
  // damage rects, and returns true if full-frame damage is required.
  bool ComputeFrameDamage(std::span<const ResolvedLayer> layers, uint32_t display_width,
                          uint32_t display_height, std::vector<types::Rectangle>* out_damage) const;

  void EnsureTargetCount(uint32_t vmo_count);

  std::vector<TargetState> targets_;
  // Reusable per-call scratch buffer cleared and consumed within `PrepareGpuFrame()` (not
  // persistent state across calls).
  std::vector<types::Rectangle> frame_damage_;
  std::vector<LayerSnapshot> prev_layers_;
  std::optional<uint32_t> pending_render_vmo_;
  bool has_prev_gpu_frame_ = false;
  uint32_t last_gpu_vmo_ = 0;
  uint32_t last_display_width_ = 0;
  uint32_t last_display_height_ = 0;
  bool last_render_in_protected_ = false;
  bool last_apply_color_conversion_ = false;
  uint64_t last_color_conversion_version_ = 0;
  bool last_has_debug_overlay_ = false;
};

}  // namespace flatland

#endif  // SRC_UI_SCENIC_LIB_FLATLAND_ENGINE_DISPLAY_DAMAGE_TRACKER_H_
