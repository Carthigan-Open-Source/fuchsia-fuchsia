// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/flatland/engine/display_damage_tracker.h"

#include <lib/syslog/cpp/macros.h>

#include <algorithm>
#include <climits>
#include <cmath>
#include <cstddef>
#include <cstdint>
#include <variant>

#include "src/ui/scenic/lib/flatland/image_import/imported_collection.h"
#include "src/ui/scenic/lib/flatland/image_import/imported_image.h"

namespace flatland {
namespace {

// Upper bound on per-target accumulated damage rects before falling back to full-frame damage,
// bounding per-frame rect-merging work and memory.
constexpr size_t kMaxPendingDamageRectsPerTarget = 16;

types::Rectangle ClampDoubleRectToDisplay(double x0, double y0, double x1, double y1,
                                          uint32_t display_width, uint32_t display_height) {
  // Display-pixel tolerance nudging edges slightly inward before `floor()`/`ceil()` so
  // floating-point noise near integer pixel boundaries does not expand a rect by 1 px.
  constexpr double kEpsilon = 1e-5;
  const double max_w = static_cast<double>(display_width);
  const double max_h = static_cast<double>(display_height);
  const double cx0 = std::clamp(std::floor(x0 + kEpsilon), 0.0, max_w);
  const double cy0 = std::clamp(std::floor(y0 + kEpsilon), 0.0, max_h);
  const double cx1 = std::clamp(std::ceil(x1 - kEpsilon), 0.0, max_w);
  const double cy1 = std::clamp(std::ceil(y1 - kEpsilon), 0.0, max_h);
  if (cx1 <= cx0 || cy1 <= cy0) {
    return types::Rectangle();
  }
  return types::Rectangle({
      .x = static_cast<int32_t>(cx0),
      .y = static_cast<int32_t>(cy0),
      .width = static_cast<int32_t>(cx1 - cx0),
      .height = static_cast<int32_t>(cy1 - cy0),
  });
}

types::Rectangle DestRectToDisplay(const types::RectangleF& dest, uint32_t display_width,
                                   uint32_t display_height) {
  return ClampDoubleRectToDisplay(dest.x(), dest.y(), static_cast<double>(dest.x()) + dest.width(),
                                  static_cast<double>(dest.y()) + dest.height(), display_width,
                                  display_height);
}

bool ContainsRect(const types::Rectangle& outer, const types::Rectangle& inner) {
  return outer.x() <= inner.x() && outer.y() <= inner.y() &&
         static_cast<int64_t>(outer.x()) + outer.width() >=
             static_cast<int64_t>(inner.x()) + inner.width() &&
         static_cast<int64_t>(outer.y()) + outer.height() >=
             static_cast<int64_t>(inner.y()) + inner.height();
}

// Inserts `rect` into `*rects`, skipping if already contained by an existing entry and evicting
// any existing entries contained by `rect`. Returns true (and clears `*rects`) if inserting would
// exceed `kMaxPendingDamageRectsPerTarget`.
bool InsertOrSubsumeDamageRect(std::vector<types::Rectangle>* rects, const types::Rectangle& rect) {
  const bool already_covered = std::any_of(
      rects->begin(), rects->end(),
      [&rect](const types::Rectangle& existing) { return ContainsRect(existing, rect); });
  if (already_covered) {
    return false;
  }
  std::erase_if(*rects,
                [&rect](const types::Rectangle& existing) { return ContainsRect(rect, existing); });
  if (rects->size() >= kMaxPendingDamageRectsPerTarget) {
    rects->clear();
    return true;
  }
  rects->push_back(rect);
  return false;
}

bool HasSameVisualStyle(const ResolvedLayer& curr, const SrcToDest& prev_geometry,
                        const std::array<float, 4>& prev_multiply_color,
                        const types::BlendMode& prev_blend_mode) {
  // Use exact field equality rather than `SrcToDest::operator==` (epsilon 0.001 px) so slow
  // sub-epsilon motion does not silently drift across frames.
  return curr.geometry.src == prev_geometry.src && curr.geometry.dest == prev_geometry.dest &&
         curr.geometry.transform == prev_geometry.transform &&
         curr.multiply_color == prev_multiply_color && curr.blend_mode == prev_blend_mode;
}

bool IsRotated90Or270(types::RotateFlip transform) {
  switch (transform.enum_value()) {
    case types::RotateFlip::Enum::kRotateCcw90:
    case types::RotateFlip::Enum::kRotateCcw90ReflectX:
    case types::RotateFlip::Enum::kRotateCcw90ReflectY:
    case types::RotateFlip::Enum::kRotateCcw270:
      return true;
    case types::RotateFlip::Enum::kIdentity:
    case types::RotateFlip::Enum::kReflectX:
    case types::RotateFlip::Enum::kReflectY:
    case types::RotateFlip::Enum::kRotateCcw180:
      return false;
  }
}

}  // namespace

types::Rectangle DisplayDamageTracker::MapSourceDamageToDisplay(const ResolvedLayer& layer,
                                                                const types::Rectangle& src_damage,
                                                                uint32_t display_width,
                                                                uint32_t display_height) {
  if (src_damage.width() <= 0 || src_damage.height() <= 0 || display_width == 0 ||
      display_height == 0) {
    return types::Rectangle();
  }

  const SrcToDest& geometry = layer.geometry;
  if (geometry.dest.width() <= 0.f || geometry.dest.height() <= 0.f) {
    return types::Rectangle();
  }

  const auto* img = std::get_if<ResolvedLayer::ImageContent>(&layer.content);
  float src_x = geometry.src.x();
  float src_y = geometry.src.y();
  float src_w = geometry.src.width();
  float src_h = geometry.src.height();
  if (src_w <= 0.f || src_h <= 0.f) {
    if (!img || img->width == 0 || img->height == 0) {
      return DestRectToDisplay(geometry.dest, display_width, display_height);
    }
    src_x = 0.f;
    src_y = 0.f;
    src_w = static_cast<float>(img->width);
    src_h = static_cast<float>(img->height);
  }

  const bool is_subsampled_yuv = img != nullptr && img->image != nullptr &&
                                 img->image->collection() != nullptr &&
                                 img->image->collection()->is_subsampled_yuv();

  const bool rotated = IsRotated90Or270(geometry.transform);
  const float expected_dest_w = rotated ? src_h : src_w;
  const float expected_dest_h = rotated ? src_w : src_h;
  const bool is_scaled_or_fractional =
      expected_dest_w != geometry.dest.width() || expected_dest_h != geometry.dest.height() ||
      std::floor(geometry.dest.x()) != geometry.dest.x() ||
      std::floor(geometry.dest.y()) != geometry.dest.y() || std::floor(src_x) != src_x ||
      std::floor(src_y) != src_y || std::floor(src_w) != src_w || std::floor(src_h) != src_h;

  const double sx0 = static_cast<double>(src_x);
  const double sy0 = static_cast<double>(src_y);
  const double sw = static_cast<double>(src_w);
  const double sh = static_cast<double>(src_h);

  double dmg_x0 = static_cast<double>(src_damage.x());
  double dmg_y0 = static_cast<double>(src_damage.y());
  double dmg_x1 = dmg_x0 + static_cast<double>(src_damage.width());
  double dmg_y1 = dmg_y0 + static_cast<double>(src_damage.height());
  if (is_subsampled_yuv || is_scaled_or_fractional) {
    // Expand in source space before clipping to `geometry.src`: bilinear filtering reads up to 1
    // source texel across crop edges and scales proportionally on upscales, while `1 / scale`
    // keeps at least a 1 px dest margin when downscaling. Chroma-subsampled YUV images require
    // unconditional >= 3 source-texel padding to cover 4:2:0 linear chroma filter bleed across
    // odd/cosited-even boundaries even at 1:1 integer alignment.
    const double scale_u =
        static_cast<double>(rotated ? geometry.dest.height() : geometry.dest.width()) / sw;
    const double scale_v =
        static_cast<double>(rotated ? geometry.dest.width() : geometry.dest.height()) / sh;
    const double min_src_pad = is_subsampled_yuv ? 3.0 : 1.0;
    const double pad_u = std::max(min_src_pad, 1.0 / scale_u);
    const double pad_v = std::max(min_src_pad, 1.0 / scale_v);
    dmg_x0 -= pad_u;
    dmg_y0 -= pad_v;
    dmg_x1 += pad_u;
    dmg_y1 += pad_v;
  }

  // Intersect source damage with the sampled source region.
  const double ix0 = std::max(sx0, dmg_x0);
  const double iy0 = std::max(sy0, dmg_y0);
  const double ix1 = std::min(sx0 + sw, dmg_x1);
  const double iy1 = std::min(sy0 + sh, dmg_y1);
  if (ix1 <= ix0 || iy1 <= iy0) {
    return types::Rectangle();
  }

  // Normalized coordinates within `src` in [0, 1] using double precision to avoid 1px rounding
  // errors on exact integer multiples (e.g., 0.3f * 200.f).
  const double su0 = (ix0 - sx0) / sw;
  const double su1 = (ix1 - sx0) / sw;
  const double sv0 = (iy0 - sy0) / sh;
  const double sv1 = (iy1 - sy0) / sh;

  // Map normalized `src` bounds to normalized `dest` bounds matching `GetNormalizedUvRect()` in
  // `vk_renderer.cc`.
  double dx0 = 0.0;
  double dx1 = 1.0;
  double dy0 = 0.0;
  double dy1 = 1.0;
  switch (geometry.transform.enum_value()) {
    case types::RotateFlip::Enum::kIdentity:
      dx0 = su0;
      dx1 = su1;
      dy0 = sv0;
      dy1 = sv1;
      break;
    case types::RotateFlip::Enum::kReflectX:
      dx0 = su0;
      dx1 = su1;
      dy0 = 1.0 - sv1;
      dy1 = 1.0 - sv0;
      break;
    case types::RotateFlip::Enum::kReflectY:
      dx0 = 1.0 - su1;
      dx1 = 1.0 - su0;
      dy0 = sv0;
      dy1 = sv1;
      break;
    case types::RotateFlip::Enum::kRotateCcw180:
      dx0 = 1.0 - su1;
      dx1 = 1.0 - su0;
      dy0 = 1.0 - sv1;
      dy1 = 1.0 - sv0;
      break;
    case types::RotateFlip::Enum::kRotateCcw90:
      dx0 = sv0;
      dx1 = sv1;
      dy0 = 1.0 - su1;
      dy1 = 1.0 - su0;
      break;
    case types::RotateFlip::Enum::kRotateCcw90ReflectX:
      dx0 = sv0;
      dx1 = sv1;
      dy0 = su0;
      dy1 = su1;
      break;
    case types::RotateFlip::Enum::kRotateCcw90ReflectY:
      dx0 = 1.0 - sv1;
      dx1 = 1.0 - sv0;
      dy0 = 1.0 - su1;
      dy1 = 1.0 - su0;
      break;
    case types::RotateFlip::Enum::kRotateCcw270:
      dx0 = 1.0 - sv1;
      dx1 = 1.0 - sv0;
      dy0 = su0;
      dy1 = su1;
      break;
  }

  const double out_x0 = static_cast<double>(geometry.dest.x()) + dx0 * geometry.dest.width();
  const double out_x1 = static_cast<double>(geometry.dest.x()) + dx1 * geometry.dest.width();
  const double out_y0 = static_cast<double>(geometry.dest.y()) + dy0 * geometry.dest.height();
  const double out_y1 = static_cast<double>(geometry.dest.y()) + dy1 * geometry.dest.height();

  return ClampDoubleRectToDisplay(out_x0, out_y0, out_x1, out_y1, display_width, display_height);
}

DisplayDamageTracker::LayerSnapshot DisplayDamageTracker::SnapshotLayer(
    const ResolvedLayer& layer) {
  LayerSnapshot snap{
      .layer_handle = layer.layer_handle,
      .geometry = layer.geometry,
      .multiply_color = layer.multiply_color,
      .blend_mode = layer.blend_mode,
  };
  if (const auto* img = std::get_if<ResolvedLayer::ImageContent>(&layer.content)) {
    snap.is_image = true;
    snap.image_id = img->image_id;
    snap.image_width = img->width;
    snap.image_height = img->height;
    snap.content_serial = img->content_serial;
  } else {
    const auto& solid = std::get<ResolvedLayer::SolidColorContent>(layer.content);
    snap.is_image = false;
    snap.solid_color = solid.color;
  }
  return snap;
}

bool DisplayDamageTracker::ComputeFrameDamage(std::span<const ResolvedLayer> layers,
                                              uint32_t display_width, uint32_t display_height,
                                              std::vector<types::Rectangle>* out_damage) const {
  FX_DCHECK(has_prev_gpu_frame_);
  out_damage->clear();

  const types::Rectangle full_display({
      .x = 0,
      .y = 0,
      .width = static_cast<int32_t>(display_width),
      .height = static_cast<int32_t>(display_height),
  });
  auto append_or_full_damage = [&](const types::Rectangle& rect) -> bool {
    if (rect.width() <= 0 || rect.height() <= 0) {
      return false;
    }
    if (rect == full_display) {
      out_damage->clear();
      return true;
    }
    return InsertOrSubsumeDamageRect(out_damage, rect);
  };

  const size_t common = std::min(prev_layers_.size(), layers.size());
  for (size_t i = 0; i < common; ++i) {
    const LayerSnapshot& prev = prev_layers_[i];
    const ResolvedLayer& curr = layers[i];
    const bool curr_is_image = std::holds_alternative<ResolvedLayer::ImageContent>(curr.content);

    if (curr.layer_handle == LayerHandle() || prev.layer_handle != curr.layer_handle ||
        prev.is_image != curr_is_image ||
        !HasSameVisualStyle(curr, prev.geometry, prev.multiply_color, prev.blend_mode)) {
      const types::Rectangle prev_dest =
          DestRectToDisplay(prev.geometry.dest, display_width, display_height);
      const types::Rectangle curr_dest =
          DestRectToDisplay(curr.geometry.dest, display_width, display_height);
      if (append_or_full_damage(prev_dest)) {
        return true;
      }
      if (curr_dest != prev_dest && append_or_full_damage(curr_dest)) {
        return true;
      }
      continue;
    }

    if (!curr_is_image) {
      const auto& solid = std::get<ResolvedLayer::SolidColorContent>(curr.content);
      if (solid.color != prev.solid_color) {
        if (append_or_full_damage(
                DestRectToDisplay(curr.geometry.dest, display_width, display_height))) {
          return true;
        }
      }
      continue;
    }

    const auto& img = std::get<ResolvedLayer::ImageContent>(curr.content);
    // A non-fatal `kFailed` GPU import will be omitted by `VkRenderer`: force full `dest` damage
    // so neither a sub-rect hint nor `[{0, 0, 0, 0}]` can cause tearing, keep stale pixels via
    // `SkipRender`, or suppress `OmittedLayerReason::kGpuImportFailed` reporting. Check
    // `== ImportState::kFailed` specifically so `kNotStarted` test fixtures still exercise partial
    // damage.
    if (img.image != nullptr && img.image->gpu_state() == ImportState::kFailed) {
      if (append_or_full_damage(
              DestRectToDisplay(curr.geometry.dest, display_width, display_height))) {
        return true;
      }
      continue;
    }

    // Image dimension changes alter the effective sampling rect when `geometry.src` uses the
    // empty-axis full-image fallback, and can never safely reuse stale pixels via a sub-rect or
    // no-damage sentinel.
    if (img.width != prev.image_width || img.height != prev.image_height) {
      if (append_or_full_damage(
              DestRectToDisplay(curr.geometry.dest, display_width, display_height))) {
        return true;
      }
      continue;
    }

    if (img.image_id == prev.image_id && img.content_serial == prev.content_serial) {
      // Static layer: neither the image binding nor its content serial changed.
      continue;
    }

    // `hint_damage_rects` covers only the single most recent update, so any non-contiguous
    // `content_serial` (squashed frames, unchanged serial with a new `image_id`, or serial reset)
    // must fall back to full `dest` damage.
    if (img.content_serial != prev.content_serial + 1) {
      if (append_or_full_damage(
              DestRectToDisplay(curr.geometry.dest, display_width, display_height))) {
        return true;
      }
      continue;
    }

    // Layer content changed by one update. Inspect `hint_damage_rects`:
    // - `[{0, 0, 0, 0}]`: explicitly unchanged.
    // - `[]`: full `dest` damaged.
    // - Non-empty: map each source damage rect to display space.
    if (IsNoDamageSentinel(img.hint_damage_rects)) {
      continue;
    }
    if (img.hint_damage_rects.empty()) {
      if (append_or_full_damage(
              DestRectToDisplay(curr.geometry.dest, display_width, display_height))) {
        return true;
      }
      continue;
    }
    for (const types::Rectangle& src_rect : img.hint_damage_rects) {
      if (append_or_full_damage(
              MapSourceDamageToDisplay(curr, src_rect, display_width, display_height))) {
        return true;
      }
    }
  }

  // Layers removed from the top of the stack damage their previous destinations.
  for (size_t i = common; i < prev_layers_.size(); ++i) {
    if (append_or_full_damage(
            DestRectToDisplay(prev_layers_[i].geometry.dest, display_width, display_height))) {
      return true;
    }
  }
  // Layers added to the top of the stack damage their new destinations.
  for (size_t i = common; i < layers.size(); ++i) {
    if (append_or_full_damage(
            DestRectToDisplay(layers[i].geometry.dest, display_width, display_height))) {
      return true;
    }
  }
  return false;
}

void DisplayDamageTracker::EnsureTargetCount(uint32_t vmo_count) {
  if (targets_.size() != vmo_count) {
    targets_.clear();
    targets_.resize(vmo_count);
    for (TargetState& t : targets_) {
      t.pending_damage.reserve(kMaxPendingDamageRectsPerTarget);
    }
    frame_damage_.reserve(kMaxPendingDamageRectsPerTarget);
    has_prev_gpu_frame_ = false;
    pending_render_vmo_.reset();
  }
}

DisplayDamageTracker::FramePlan DisplayDamageTracker::PrepareGpuFrame(const FrameArgs& args) {
  FX_DCHECK(!pending_render_vmo_.has_value());
  FX_DCHECK(args.vmo_count > 0);
  FX_DCHECK(args.curr_vmo < args.vmo_count);
  FX_DCHECK(args.display_width > 0 && args.display_width <= static_cast<uint32_t>(INT32_MAX));
  FX_DCHECK(args.display_height > 0 && args.display_height <= static_cast<uint32_t>(INT32_MAX));

  EnsureTargetCount(args.vmo_count);

  const bool mode_changed = !has_prev_gpu_frame_ || args.display_width != last_display_width_ ||
                            args.display_height != last_display_height_ ||
                            args.render_in_protected != last_render_in_protected_ ||
                            args.apply_color_conversion != last_apply_color_conversion_ ||
                            (args.apply_color_conversion &&
                             args.color_conversion_version != last_color_conversion_version_) ||
                            args.has_debug_overlay || last_has_debug_overlay_;

  frame_damage_.clear();
  bool frame_full_damage = mode_changed;
  if (!mode_changed) {
    frame_full_damage =
        ComputeFrameDamage(args.layers, args.display_width, args.display_height, &frame_damage_);
  }

  // Fast exit on zero-damage frames: keep geometry, visual style, and mode state untouched so a
  // skipped frame cannot cause slow-motion drift, while advancing `image_id` and `content_serial`
  // in place so subsequent `prev + 1` frames retain serial continuity.
  if (args.allow_skip_render && !frame_full_damage && frame_damage_.empty() &&
      has_prev_gpu_frame_ && last_gpu_vmo_ < targets_.size() &&
      targets_[last_gpu_vmo_].initialized && !targets_[last_gpu_vmo_].full_damage &&
      targets_[last_gpu_vmo_].pending_damage.empty()) {
    const size_t common = std::min(prev_layers_.size(), args.layers.size());
    for (size_t i = 0; i < common; ++i) {
      if (prev_layers_[i].layer_handle != LayerHandle() &&
          prev_layers_[i].layer_handle == args.layers[i].layer_handle && prev_layers_[i].is_image) {
        if (const auto* img = std::get_if<ResolvedLayer::ImageContent>(&args.layers[i].content)) {
          if (img->image_id != prev_layers_[i].image_id ||
              img->width != prev_layers_[i].image_width ||
              img->height != prev_layers_[i].image_height ||
              img->content_serial != prev_layers_[i].content_serial) {
            prev_layers_[i].image_id = img->image_id;
            prev_layers_[i].image_width = img->width;
            prev_layers_[i].image_height = img->height;
            prev_layers_[i].content_serial = img->content_serial;
          }
        }
      }
    }
    return SkipRender{.reuse_vmo = last_gpu_vmo_};
  }

  // Save snapshot for next frame's diff.
  prev_layers_.clear();
  prev_layers_.reserve(args.layers.size());
  for (const ResolvedLayer& layer : args.layers) {
    prev_layers_.push_back(SnapshotLayer(layer));
  }
  last_display_width_ = args.display_width;
  last_display_height_ = args.display_height;
  last_render_in_protected_ = args.render_in_protected;
  last_apply_color_conversion_ = args.apply_color_conversion;
  last_color_conversion_version_ = args.color_conversion_version;
  last_has_debug_overlay_ = args.has_debug_overlay;

  // Accumulate this frame's damage onto every initialized render target in the swapchain.
  for (TargetState& target : targets_) {
    if (!target.initialized) {
      continue;
    }
    if (frame_full_damage) {
      target.full_damage = true;
      target.pending_damage.clear();
    } else if (!target.full_damage) {
      for (const types::Rectangle& rect : frame_damage_) {
        if (InsertOrSubsumeDamageRect(&target.pending_damage, rect)) {
          target.full_damage = true;
          break;
        }
      }
    }
  }

  pending_render_vmo_ = args.curr_vmo;
  // When `SkipRender` was declined (for example, `allow_skip_render` is false) on an already-clean
  // target, returning `FullDamage{}` preserves the invariant that `PartialDamage::damage_rects` is
  // always non-empty.
  if (args.curr_vmo >= targets_.size() || !targets_[args.curr_vmo].initialized ||
      targets_[args.curr_vmo].full_damage || targets_[args.curr_vmo].pending_damage.empty()) {
    return FullDamage{};
  }
  return PartialDamage{.damage_rects = targets_[args.curr_vmo].pending_damage};
}

void DisplayDamageTracker::OnGpuFrameRendered(uint32_t rendered_vmo) {
  FX_DCHECK(pending_render_vmo_.has_value());
  FX_DCHECK(*pending_render_vmo_ == rendered_vmo);
  FX_DCHECK(rendered_vmo < targets_.size());
  pending_render_vmo_.reset();

  if (rendered_vmo < targets_.size()) {
    targets_[rendered_vmo].initialized = true;
    targets_[rendered_vmo].full_damage = false;
    targets_[rendered_vmo].pending_damage.clear();
    has_prev_gpu_frame_ = true;
    last_gpu_vmo_ = rendered_vmo;
  }
}

void DisplayDamageTracker::Reset() {
  if (!has_prev_gpu_frame_ && !pending_render_vmo_.has_value() && prev_layers_.empty()) {
    return;
  }
  for (TargetState& t : targets_) {
    t.initialized = false;
    t.full_damage = true;
    t.pending_damage.clear();
  }
  prev_layers_.clear();
  pending_render_vmo_.reset();
  has_prev_gpu_frame_ = false;
  last_has_debug_overlay_ = false;
}

}  // namespace flatland
