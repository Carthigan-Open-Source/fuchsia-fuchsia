// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_A11Y_LIB_VIEW_VIEW_COORDINATE_CONVERTER_H_
#define SRC_UI_A11Y_LIB_VIEW_VIEW_COORDINATE_CONVERTER_H_

#include <fuchsia/math/cpp/fidl.h>
#include <fuchsia/ui/observation/geometry/cpp/fidl.h>
#include <fuchsia/ui/observation/scope/cpp/fidl.h>
#include <fuchsia/ui/views/cpp/fidl.h>
#include <lib/sys/cpp/component_context.h>

#include <cstddef>
#include <optional>
#include <vector>

namespace a11y {

// A helper class to convert between Scenic View coordinate spaces.
class ViewCoordinateConverter {
 public:
  // Callback that can be registered to be called whenever there is a change in view geometry.
  using OnGeometryChangeCallback = fit::function<void()>;

  // |context_view_ref_koid| serves as the context view when registering a new geometry observer.
  // Please check fuchsia.ui.observation.scope.Registry for full details.
  ViewCoordinateConverter(fuchsia::ui::observation::scope::RegistryPtr registry,
                          zx_koid_t context_view_ref_koid);

  virtual ~ViewCoordinateConverter() = default;

  // Converts `coordinate` from `view_ref_koid` space into `context_view_ref_koid_` space using
  // only the newest snapshot (detached views are evicted on each valid snapshot). Returns
  // `coordinate` unchanged when `view_ref_koid` equals `context_view_ref_koid_` and is present.
  // Returns `std::nullopt` if `view_ref_koid` is absent, has a non-90-degree rotation, or the
  // cache was cleared to fail closed (due to an unrecognized `Error` bit, an error with no
  // updates, or a newest snapshot lacking `views`) until a later snapshot includes `views`.
  virtual std::optional<fuchsia::math::PointF> Convert(zx_koid_t view_ref_koid,
                                                       fuchsia::math::PointF coordinate) const;

  // Registers a callback invoked once per `WatchResponse` whose newest snapshot (`updates.back()`)
  // has non-empty `views` (even if unchanged) and once on each non-empty to empty cache transition
  // (including fail-closed clears). Suppresses repeated empty states and error-free responses with
  // no updates.
  virtual void RegisterCallback(OnGeometryChangeCallback callback);

  // Returns the number of cached view transforms.
  size_t cached_view_count_for_testing() const { return view_transforms_.size(); }

 private:
  // Space data about a particular view V in W. For this object, W is always
  // |context_view_ref_koid_|.
  struct ViewData {
    // The origin of view V in V coordinates.
    fuchsia::math::PointF origin;
    // The origin of view V in W coordinates.
    fuchsia::math::PointF origin_in_context;
    // The clockwise rotation about the origin of V, in degrees.
    float angle;
    // A scaling factor applied to the x-axis to convert from V coordinates to W.
    float x_scale;
    // A scaling factor applied to the y-axis to convert from V coordinates to W.
    float y_scale;
  };

  struct ViewEntry {
    zx_koid_t view_ref_koid;
    ViewData data;
  };

  // Processes a response from the geometry observer, storing relevant view data used to perform
  // conversions.
  void ProcessResponse(fuchsia::ui::observation::geometry::WatchResponse response);

  // Clears `view_transforms_` and notifies registered callbacks if the cache was non-empty.
  // Returns true if `view_transforms_` transitioned from non-empty to empty.
  bool ClearViewTransforms();

  // Invokes all registered geometry change callbacks.
  void NotifyCallbacks();

  // Helper method to watch for the next geometry watcher response.
  void Watch();

  // The context ViewRef's koid observing geometry changes.
  zx_koid_t context_view_ref_koid_;

  // Transform data for each view in the latest snapshot, used to convert into the context view's
  // coordinate space. Bounded by `fuchsia.ui.observation.geometry.MAX_VIEW_COUNT`.
  std::vector<ViewEntry> view_transforms_;

  fuchsia::ui::observation::geometry::ViewTreeWatcherPtr watcher_;

  std::vector<OnGeometryChangeCallback> callbacks_;
};

}  // namespace a11y

#endif  // SRC_UI_A11Y_LIB_VIEW_VIEW_COORDINATE_CONVERTER_H_
