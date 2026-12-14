// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/a11y/lib/view/view_coordinate_converter.h"

#include <fuchsia/ui/observation/scope/cpp/fidl.h>
#include <lib/syslog/cpp/macros.h>
#include <zircon/status.h>

#include <algorithm>
#include <cmath>
#include <cstdint>

namespace a11y {

// Used for floating point comparisons.
constexpr float kEpsilon = 1.e-10f;

// Overflow flags that still allow applying `updates.back()` when its `views` vector is present.
// Any other `Error` bit (known or unknown) fails closed by clearing cached transforms.
constexpr fuchsia::ui::observation::geometry::Error kRecoverableErrors =
    fuchsia::ui::observation::geometry::Error::CHANNEL_OVERFLOW |
    fuchsia::ui::observation::geometry::Error::BUFFER_OVERFLOW |
    fuchsia::ui::observation::geometry::Error::VIEWS_OVERFLOW;

ViewCoordinateConverter::ViewCoordinateConverter(
    fuchsia::ui::observation::scope::RegistryPtr registry, zx_koid_t context_view_ref_koid)
    : context_view_ref_koid_(context_view_ref_koid) {
  registry.set_error_handler([](zx_status_t status) {
    FX_LOGS(ERROR) << "Error from fuchsia::ui::observation::scope::Registry: "
                   << zx_status_get_string(status);
  });

  registry->RegisterScopedViewTreeWatcher(context_view_ref_koid_, watcher_.NewRequest(), []() {});
  watcher_.set_error_handler([](zx_status_t status) {
    FX_LOGS(ERROR) << "Error from fuchsia::ui::observation::geometry::ViewTreeWatcher: "
                   << zx_status_get_string(status);
  });

  Watch();
}

void ViewCoordinateConverter::ProcessResponse(
    fuchsia::ui::observation::geometry::WatchResponse response) {
  if (!response.has_updates() || response.updates().empty()) {
    if (response.has_error()) {
      // An error with no snapshots (such as `CHANNEL_OVERFLOW` dropping even the newest snapshot)
      // means cached geometry may be stale. Fail closed instead of serving outdated coordinates.
      if (ClearViewTransforms()) {
        FX_LOGS(WARNING) << "Clearing cached view transforms after ViewTreeWatcher response "
                            "with no updates and error="
                         << static_cast<uint32_t>(response.error());
      }
    }
    return;
  }

  // Reject unknown or unallowlisted `flexible bits` errors before reading `updates.back()`.
  // In HLCPP, `operator~()` masks by `kMask`, so `has_unknown_bits()` is also required.
  if (response.has_error()) {
    const auto error = response.error();
    if (error.has_unknown_bits() || static_cast<bool>(error & ~kRecoverableErrors)) {
      if (ClearViewTransforms()) {
        FX_LOGS(WARNING) << "Clearing cached view transforms due to unrecognized "
                            "ViewTreeWatcher error="
                         << static_cast<uint32_t>(error);
      }
      return;
    }
  }

  // Only the newest snapshot reflects the current view tree. Apply it even if
  // `response.has_error()` is set (for example, `CHANNEL_OVERFLOW`, `BUFFER_OVERFLOW`, or
  // `VIEWS_OVERFLOW` on an earlier snapshot in the batch) as long as `views` is present. If
  // `views` is unset on the newest snapshot (due to `VIEWS_OVERFLOW`), fail closed rather than
  // falling back to stale earlier snapshots.
  const auto& view_tree_snapshot = response.updates().back();
  if (!view_tree_snapshot.has_views()) {
    if (ClearViewTransforms()) {
      FX_LOGS(WARNING) << "Clearing cached view transforms because newest ViewTreeSnapshot "
                          "omits views (error="
                       << (response.has_error() ? static_cast<uint32_t>(response.error()) : 0u)
                       << ")";
    }
    return;
  }

  // Routing an empty `views` vector (for example, when the context view disconnects) through
  // `ClearViewTransforms()` suppresses repeat callbacks when the cache is already empty.
  const auto& views = view_tree_snapshot.views();
  if (views.empty()) {
    ClearViewTransforms();
    return;
  }

  // Each snapshot contains the context view and its attached descendants (up to `MAX_VIEW_COUNT`).
  // Rebuilding `view_transforms_` evicts detached views and bounds memory usage while reusing the
  // vector's existing capacity.
  view_transforms_.clear();
  view_transforms_.reserve(views.size());
  for (const auto& view : views) {
    const auto& extent = view.layout().extent;
    const auto& extent_in_context = view.extent_in_context();
    const float view_width = std::abs(extent.max.x - extent.min.x);
    const float view_height = std::abs(extent.max.y - extent.min.y);

    // We have to do this computation instead of reading the scale that the geometry watcher
    // reports, because that scale is not relative to the context view.
    view_transforms_.push_back(ViewEntry{
        .view_ref_koid = view.view_ref_koid(),
        .data = ViewData{
            .origin = {extent.min.x, extent.min.y},
            .origin_in_context = {extent_in_context.origin.x, extent_in_context.origin.y},
            .angle = extent_in_context.angle_degrees,
            .x_scale = extent_in_context.width / view_width,
            .y_scale = extent_in_context.height / view_height,
        },
    });
  }

  NotifyCallbacks();
}

bool ViewCoordinateConverter::ClearViewTransforms() {
  if (view_transforms_.empty()) {
    return false;
  }
  view_transforms_.clear();
  NotifyCallbacks();
  return true;
}

void ViewCoordinateConverter::NotifyCallbacks() {
  for (auto& callback : callbacks_) {
    callback();
  }
}

std::optional<fuchsia::math::PointF> ViewCoordinateConverter::Convert(
    zx_koid_t view_ref_koid, fuchsia::math::PointF coordinate) const {
  const auto it = std::find_if(
      view_transforms_.begin(), view_transforms_.end(),
      [view_ref_koid](const ViewEntry& entry) { return entry.view_ref_koid == view_ref_koid; });
  if (it == view_transforms_.end()) {
    return std::nullopt;
  }

  if (view_ref_koid == context_view_ref_koid_) {
    return coordinate;
  }

  const auto& view_data = it->data;

  // First, compute an offset of the coordinate to its origin, and convert this offset into context
  // view scale.
  const float x_offset = view_data.x_scale * (coordinate.x - view_data.origin.x);
  const float y_offset = view_data.y_scale * (coordinate.y - view_data.origin.y);

  fuchsia::math::PointF context_point;

  // Map `view_data.angle` to the range [0., 360.)
  const float angle = fmod(360.f + fmod(view_data.angle, 360.f), 360.f);
  if (abs(angle - 0.0) < kEpsilon) {
    context_point.x = view_data.origin_in_context.x + x_offset;
    context_point.y = view_data.origin_in_context.y + y_offset;
    return context_point;
  } else if (abs(angle - 90.0) < kEpsilon) {
    context_point.x = view_data.origin_in_context.x + y_offset;
    context_point.y = view_data.origin_in_context.y - x_offset;
    return context_point;
  } else if (abs(angle - 180.0) < kEpsilon) {
    context_point.x = view_data.origin_in_context.x - x_offset;
    context_point.y = view_data.origin_in_context.y - y_offset;
    return context_point;
  } else if (abs(angle - 270.0) < kEpsilon) {
    context_point.x = view_data.origin_in_context.x - y_offset;
    context_point.y = view_data.origin_in_context.y + x_offset;
    return context_point;
  }

  FX_LOGS(WARNING)
      << "ViewCoordinateConverter can't handle rotations that aren't a multiple of 90 degrees, returning nullopt";
  return std::nullopt;
}

void ViewCoordinateConverter::Watch() {
  watcher_->Watch([this](fuchsia::ui::observation::geometry::WatchResponse response) {
    ProcessResponse(std::move(response));
    Watch();
  });
}

void ViewCoordinateConverter::RegisterCallback(OnGeometryChangeCallback callback) {
  callbacks_.push_back(std::move(callback));
}

}  // namespace a11y
