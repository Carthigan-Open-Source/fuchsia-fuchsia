// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_DISPLAY_DISPLAY_MANAGER_H_
#define SRC_UI_SCENIC_LIB_DISPLAY_DISPLAY_MANAGER_H_

#include <fidl/fuchsia.hardware.display.types/cpp/fidl.h>
#include <fidl/fuchsia.hardware.display/cpp/fidl.h>
#include <lib/fit/function.h>
#include <lib/inspect/cpp/inspect.h>

#include <map>
#include <optional>

#include "src/lib/fxl/macros.h"
#include "src/ui/scenic/lib/display/coordinator_proxy/coordinator_proxy.h"
#include "src/ui/scenic/lib/display/display.h"
#include "src/ui/scenic/lib/display/display_coordinator_listener.h"
#include "src/ui/scenic/lib/display/fidl_typedefs.h"
#include "src/ui/scenic/lib/utils/range_inclusive.h"

namespace display {

struct DisplayModeConstraints {
  utils::RangeInclusive<int> width_px_range;
  utils::RangeInclusive<int> height_px_range;
  utils::RangeInclusive<int> refresh_rate_millihertz_range;

  bool ModeSatisfiesConstraints(const WireDisplayMode& mode) const;
};

// Discovers and owns the default display coordinator, and waits for and exposes the default
// display.
class DisplayManager {
 public:
  // |display_available_cb| is a one-shot callback that is triggered when the first display is
  // observed, and cleared immediately afterward.
  explicit DisplayManager(fit::closure display_available_cb);
  DisplayManager(std::optional<WireDisplayId> i_can_haz_display_id,
                 std::optional<size_t> display_mode_index_override,
                 DisplayModeConstraints display_mode_constraints, inspect::Node inspect_node,
                 fit::closure display_available_cb,
                 CoordinatorProxy::CheckConfigHeuristics check_config_heuristics =
                     {.enable_heuristics = false},
                 bool enable_multi_display = false);
  ~DisplayManager() = default;

  void BindDefaultDisplayCoordinator(
      async_dispatcher_t* dispatcher,
      fidl::ClientEnd<fuchsia_hardware_display::Coordinator> coordinator,
      fidl::ServerEnd<fuchsia_hardware_display::CoordinatorListener> coordinator_listener);

  void SetDisplayAddedCallback(fit::function<void(display::Display&)> display_added_cb);
  void SetDisplayRemovedCallback(fit::function<void(DisplayId)> display_removed_cb);

  // Gets information about the default display.
  // May return null if there isn't one.
  Display* default_display() const { return default_display_.get(); }

  // Only use this during Scenic initialization to pass a reference to FrameScheduler.
  std::shared_ptr<Display> default_display_shared() const { return default_display_; }

  // Looks up a connected display by ID. Returns nullptr if not found.
  std::shared_ptr<Display> GetDisplay(DisplayId display_id) const {
    auto it = displays_.find(display_id);
    return it != displays_.end() ? it->second : nullptr;
  }

  // All currently connected displays, ordered by DisplayId.
  const std::map<DisplayId, std::shared_ptr<Display>>& displays() const { return displays_; }

  bool multi_display_enabled() const { return enable_multi_display_; }

  const std::shared_ptr<CoordinatorProxy>& coordinator_proxy() const { return coordinator_proxy_; }

  std::shared_ptr<display::DisplayCoordinatorListener> display_coordinator_listener() {
    return display_coordinator_listener_;
  }

  // For testing.
  void SetDefaultDisplayForTests(std::shared_ptr<Display> display) {
    if (default_display_) {
      displays_.erase(default_display_->display_id());
    }
    default_display_ = std::move(display);
    if (default_display_) {
      displays_[default_display_->display_id()] = default_display_;
      if (coordinator_proxy_) {
        ConnectVsyncEnabledRequester(*default_display_);
      }
    }
    UpdateDisplayOwnershipEvent();
  }

  void AddDisplayForTests(std::shared_ptr<Display> display) {
    FX_DCHECK(display);
    const DisplayId id = display->display_id();
    if (!default_display_) {
      default_display_ = display;
    }
    displays_[id] = display;
    if (coordinator_proxy_) {
      ConnectVsyncEnabledRequester(*display);
    }
    UpdateDisplayOwnershipEvent();
  }

  void RemoveDisplayForTests(DisplayId display_id) {
    displays_.erase(display_id);
    if (default_display_ && default_display_->display_id() == display_id) {
      default_display_ = displays_.empty() ? nullptr : displays_.begin()->second;
    }
    UpdateDisplayOwnershipEvent();
  }

 private:
  void UpdateDisplayOwnershipEvent();
  void OnDisplaysChanged(fidl::VectorView<WireDisplayInfo> added,
                         fidl::VectorView<WireDisplayId> removed);
  void OnClientOwnershipChange(bool has_ownership);
  void OnLegacyVsync(WireDisplayId display_id, zx::time_monotonic timestamp,
                     WireConfigStamp displayed_config_stamp, WireVsyncAckCookie cookie);
  void OnVsync2(WireDisplayId display_id, zx::time_monotonic timestamp, WireVsyncAckCookie cookie);
  void OnConfigLatched(WireDisplayId display_id, zx::time_monotonic timestamp,
                       WireConfigStamp latched_config_stamp);
  void AcknowledgeVsyncIfNeeded(WireDisplayId display_id, WireVsyncAckCookie cookie);
  // Hooks `display`'s demand-driven `SetVsyncEnabled` requests to `coordinator_proxy_`. Sends
  // exactly one `SetVsyncEnabled(display_id, <current demand>)` immediately (split-mode opt-in).
  void ConnectVsyncEnabledRequester(Display& display);

  std::shared_ptr<CoordinatorProxy> coordinator_proxy_;

  const CoordinatorProxy::CheckConfigHeuristics check_config_heuristics_;

  std::shared_ptr<display::DisplayCoordinatorListener> display_coordinator_listener_;

  std::shared_ptr<Display> default_display_;
  std::map<DisplayId, std::shared_ptr<Display>> displays_;

  const bool enable_multi_display_ = false;

  // When new displays are detected, ignore all displays which don't match this ID.
  // TODO(https://fxbug.dev/42156949): Remove this when we have proper multi-display support.
  const std::optional<WireDisplayId> i_can_haz_display_id_;

  // When a new display is picked, use display mode with this index.
  // TODO(https://fxbug.dev/42156949): Remove this when we have proper multi-display support.
  const std::optional<size_t> display_mode_index_override_;

  const DisplayModeConstraints display_mode_constraints_;

  fit::closure display_available_cb_;
  // A boolean indicating whether or not we have ownership of the display
  // coordinator (not just individual displays). The default is no.
  bool owns_display_coordinator_ = false;

  fit::function<void(display::Display&)> display_added_cb_;
  fit::function<void(DisplayId)> display_removed_cb_;

  zx::time_monotonic last_vsync_timestamp_;
  zx::time_monotonic last_config_latched_timestamp_;

  inspect::Node inspect_node_;
  inspect::LazyNode inspect_lazy_metrics_;

  FXL_DISALLOW_COPY_AND_ASSIGN(DisplayManager);
};

}  // namespace display

#endif  // SRC_UI_SCENIC_LIB_DISPLAY_DISPLAY_MANAGER_H_
