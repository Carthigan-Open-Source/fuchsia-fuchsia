// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_BIN_MULTI_DISPLAY_COORDINATOR_H_
#define SRC_UI_SCENIC_BIN_MULTI_DISPLAY_COORDINATOR_H_

#include <fidl/fuchsia.hardware.display.types/cpp/fidl.h>
#include <lib/fit/function.h>
#include <lib/zx/time.h>

#include <map>
#include <memory>

#include "src/ui/scenic/lib/display/display.h"
#include "src/ui/scenic/lib/display/fidl_id_types.h"
#include "src/ui/scenic/lib/scheduling/default_frame_scheduler.h"

namespace scenic_impl {

// Coordinates multi-display VSync timing selection, power-mode wake rendering, and expected-present
// forwarding for `App`. Main thread only.
class MultiDisplayCoordinator {
 public:
  struct Callbacks {
    fit::function<const std::map<display::DisplayId, std::shared_ptr<display::Display>>&()>
        get_displays;
    fit::function<bool()> is_multi_display_enabled;
    fit::function<bool(display::DisplayId)> is_display_dark;
    fit::function<zx_status_t(display::DisplayId, fuchsia_hardware_display_types::PowerMode)>
        set_compositor_power_mode;
    fit::function<void(std::shared_ptr<const scheduling::VsyncTiming>, scheduling::SchedulingMode)>
        set_vsync_timing;
    fit::function<void(zx::time_monotonic)> on_hardware_vsync_edge;
    fit::function<bool(display::DisplayId)> has_renderables;
    fit::function<void()> force_render_frame;
    fit::function<void(display::DisplayId, zx::time, zx::duration)> notify_expected_present;
  };

  explicit MultiDisplayCoordinator(Callbacks callbacks);
  ~MultiDisplayCoordinator();

  MultiDisplayCoordinator(const MultiDisplayCoordinator&) = delete;
  MultiDisplayCoordinator& operator=(const MultiDisplayCoordinator&) = delete;
  MultiDisplayCoordinator(MultiDisplayCoordinator&&) = delete;
  MultiDisplayCoordinator& operator=(MultiDisplayCoordinator&&) = delete;

  // Marks `DefaultFrameScheduler` as initialized so subsequent display add/remove/power changes can
  // safely update active VSync timing, and attaches `on_hardware_vsync_edge` to `initial_display`
  // when provided.
  void MarkFrameSchedulerInitialized(
      const std::shared_ptr<display::Display>& initial_display = nullptr);

  // Updates active frame scheduler timing when a display is added (after scheduler initialization).
  void OnDisplayAdded();

  // Updates active frame scheduler timing when a display is removed.
  void OnDisplayRemoved();

  // Switches the frame scheduler's active VSync timing and `SchedulingMode` to the first non-dark
  // display when multi-display is enabled and the scheduler is initialized.
  void UpdateActiveFrameSchedulerTiming();

  // Forwards a power-mode transition to the compositor, updates active VSync timing on success,
  // and forces a wake render if `display_id` transitioned from dark to active with renderables.
  zx_status_t SetDisplayPowerMode(display::DisplayId display_id,
                                  fuchsia_hardware_display_types::PowerMode mode);

  // Forwards expected-present cadence hints to all connected non-dark displays.
  void NotifyExpectedPresent(zx::time expected_present_time, zx::duration frame_interval);

 private:
  void SetHardwareVsyncEdgeDisplay(const std::shared_ptr<display::Display>& next);

  Callbacks callbacks_;
  bool frame_scheduler_initialized_ = false;
  std::weak_ptr<display::Display> hardware_vsync_edge_display_;
};

}  // namespace scenic_impl

#endif  // SRC_UI_SCENIC_BIN_MULTI_DISPLAY_COORDINATOR_H_
