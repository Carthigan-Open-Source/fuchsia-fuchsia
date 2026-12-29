// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/bin/multi_display_coordinator.h"

#include <lib/syslog/cpp/macros.h>

namespace scenic_impl {

MultiDisplayCoordinator::MultiDisplayCoordinator(Callbacks callbacks)
    : callbacks_(std::move(callbacks)) {
  FX_DCHECK(callbacks_.get_displays);
  FX_DCHECK(callbacks_.is_multi_display_enabled);
  FX_DCHECK(callbacks_.is_display_dark);
  FX_DCHECK(callbacks_.set_compositor_power_mode);
  FX_DCHECK(callbacks_.set_vsync_timing);
  FX_DCHECK(callbacks_.on_hardware_vsync_edge);
  FX_DCHECK(callbacks_.has_renderables);
  FX_DCHECK(callbacks_.force_render_frame);
  FX_DCHECK(callbacks_.notify_expected_present);
}

MultiDisplayCoordinator::~MultiDisplayCoordinator() { SetHardwareVsyncEdgeDisplay(nullptr); }

void MultiDisplayCoordinator::MarkFrameSchedulerInitialized(
    const std::shared_ptr<display::Display>& initial_display) {
  frame_scheduler_initialized_ = true;
  SetHardwareVsyncEdgeDisplay(initial_display);
}

void MultiDisplayCoordinator::OnDisplayAdded() { UpdateActiveFrameSchedulerTiming(); }

void MultiDisplayCoordinator::OnDisplayRemoved() { UpdateActiveFrameSchedulerTiming(); }

void MultiDisplayCoordinator::UpdateActiveFrameSchedulerTiming() {
  if (!frame_scheduler_initialized_ || !callbacks_.is_multi_display_enabled()) {
    return;
  }
  for (const auto& [display_id, display] : callbacks_.get_displays()) {
    if (!callbacks_.is_display_dark(display_id)) {
      const scheduling::SchedulingMode mode = display->vrr_config().has_value()
                                                  ? scheduling::SchedulingMode::kVrr
                                                  : scheduling::SchedulingMode::kFixedRate;
      callbacks_.set_vsync_timing(display->vsync_timing(), mode);
      SetHardwareVsyncEdgeDisplay(display);
      return;
    }
  }
  SetHardwareVsyncEdgeDisplay(nullptr);
}

void MultiDisplayCoordinator::SetHardwareVsyncEdgeDisplay(
    const std::shared_ptr<display::Display>& next) {
  std::shared_ptr<display::Display> prev = hardware_vsync_edge_display_.lock();
  if (prev.get() == next.get()) {
    if (!next) {
      hardware_vsync_edge_display_.reset();
    }
    return;
  }
  if (prev) {
    prev->SetHardwareVsyncEdgeCallback(nullptr);
  }
  if (next) {
    next->SetHardwareVsyncEdgeCallback(
        [this](zx::time_monotonic timestamp) { callbacks_.on_hardware_vsync_edge(timestamp); });
    hardware_vsync_edge_display_ = next;
  } else {
    hardware_vsync_edge_display_.reset();
  }
}

zx_status_t MultiDisplayCoordinator::SetDisplayPowerMode(
    display::DisplayId display_id, fuchsia_hardware_display_types::PowerMode mode) {
  const bool was_dark = callbacks_.is_display_dark(display_id);
  const zx_status_t status = callbacks_.set_compositor_power_mode(display_id, mode);
  if (status != ZX_OK) {
    return status;
  }
  UpdateActiveFrameSchedulerTiming();
  // Frames scheduled while dark were skipped, not rendered, so the display is showing the black
  // config committed at power-off. Render the current scene now rather than leaving it black until
  // some client presents. Skip this when the scene has no renderables: the forced frame would only
  // re-commit black, and `DefaultFrameScheduler` allows one frame in flight, so an empty frame
  // waiting on the first post-wake vsync would delay the waking client's first real frame by a
  // vsync period.
  if (was_dark && !callbacks_.is_display_dark(display_id) &&
      callbacks_.has_renderables(display_id)) {
    callbacks_.force_render_frame();
  }
  return status;
}

void MultiDisplayCoordinator::NotifyExpectedPresent(zx::time expected_present_time,
                                                    zx::duration frame_interval) {
  for (const auto& [display_id, _] : callbacks_.get_displays()) {
    if (callbacks_.is_display_dark(display_id)) {
      continue;
    }
    callbacks_.notify_expected_present(display_id, expected_present_time, frame_interval);
  }
}

}  // namespace scenic_impl
