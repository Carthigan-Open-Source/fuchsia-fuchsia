// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_DISPLAY_DISPLAY_H_
#define SRC_UI_SCENIC_LIB_DISPLAY_DISPLAY_H_

#include <fidl/fuchsia.hardware.display.types/cpp/fidl.h>
#include <fidl/fuchsia.hardware.display/cpp/fidl.h>
#include <fidl/fuchsia.images2/cpp/fidl.h>
#include <fidl/fuchsia.ui.display.singleton/cpp/fidl.h>
#include <lib/fit/function.h>
#include <lib/zx/event.h>
#include <zircon/types.h>

#include <cstdint>
#include <memory>
#include <optional>
#include <unordered_map>
#include <vector>

#include "src/lib/fxl/macros.h"
#include "src/lib/fxl/memory/weak_ptr.h"
#include "src/ui/scenic/lib/display/fidl_id_types.h"
#include "src/ui/scenic/lib/scheduling/vsync_timing.h"

#include <glm/glm.hpp>

namespace display {

class VsyncIntervalEstimator;

// Controls how Scenic requests raw hardware VSync ticks (`OnVsync2`) from the display coordinator.
// Frame-latch notifications (`OnConfigLatched`) are always delivered regardless of mode.
enum class VsyncTickMode : uint8_t {
  // Fixed-rate display policy: requests hardware VSync ticks continuously from display attach for
  // the lifetime of the display so Scenic's internal frame scheduler maintains continuous phase
  // and period tracking.
  kContinuous,
  // VRR display policy: initiates zero hardware VSync ticks on its own and requests ticks only
  // while external `VsyncSource` subscribers are active (e.g., Android SurfaceFlinger).
  // `OnConfigLatched` keeps VRR phase and harmonic interval tracking active while ticks are off.
  kOnDemand,
};

// `Display` is a placeholder that provides make-believe values for screen
// resolution, vsync interval, last vsync time, etc.
class Display {
 public:
  Display(WireDisplayId id, const WireDisplayMode& mode, uint32_t width_in_mm,
          uint32_t height_in_mm, uint32_t max_layer_count,
          std::vector<fuchsia_images2::PixelFormat> pixel_formats,
          std::optional<fuchsia_hardware_display_types::VrrConfig> vrr_config = std::nullopt);
  Display(WireDisplayId id, uint32_t width_in_px, uint32_t height_in_px, uint32_t max_layer_count);
  virtual ~Display();

  using CallbackId = int;

  // VSync ticks (`OnVsync2`). In `kOnDemand` mode (VRR displays), adding the first callback
  // requests `SetVsyncEnabled(true)` and removing the last requests `SetVsyncEnabled(false)`. In
  // `kContinuous` mode (fixed-rate displays), hardware ticks remain requested regardless of
  // callback registration. Callbacks must be non-null (enforced by `FX_CHECK`) and must not add or
  // remove entries in the VSync callback table during dispatch.
  using VsyncCallback =
      fit::function<void(display::DisplayId display_id, zx::time_monotonic timestamp)>;
  CallbackId AddVsyncCallback(VsyncCallback callback);
  void RemoveVsyncCallback(CallbackId id);

  // Configuration latches (`OnConfigLatched`). Always delivered; no effect on `SetVsyncEnabled`.
  // Callbacks must be non-null (enforced by `FX_CHECK`) and must not add or remove entries in the
  // config-latched callback table during dispatch.
  using ConfigLatchedCallback =
      fit::function<void(display::DisplayId display_id, zx::time_monotonic timestamp,
                         WireConfigStamp latched_config_stamp)>;
  CallbackId AddConfigLatchedCallback(ConfigLatchedCallback callback);
  void RemoveConfigLatchedCallback(CallbackId id);

  // Installed by `DisplayManager`. Setting a non-null requester immediately invokes it once with
  // the current demand (this is Scenic's split-mode opt-in). Later invocations happen only when
  // demand changes (deduped).
  using VsyncEnabledRequester = fit::function<void(bool enabled)>;
  void SetVsyncEnabledRequester(VsyncEnabledRequester requester);

  VsyncTickMode vsync_tick_mode() const { return vsync_tick_mode_; }

  // Returns whether this display currently demands `OnVsync2` ticks (always `true` in
  // `kContinuous` mode; `!vsync_callbacks_.empty()` in `kOnDemand` mode).
  bool vsync_ticks_requested() const { return vsync_ticks_requested_; }
  // Monotonic timestamp of the most recent `false -> true` transition of `vsync_ticks_requested()`
  // (or construction time in `kContinuous` mode). Stale when `vsync_ticks_requested()` is `false`;
  // callers must gate on `vsync_ticks_requested()` before reading this value.
  zx::time_monotonic vsync_ticks_requested_since() const { return vsync_ticks_requested_since_; }
  // Timestamp of the most recent `OnVsync()` (`OnVsync2`) tick only. Unlike
  // `vsync_timing()->last_vsync_time()`, this is NOT updated by `OnConfigLatched()`, so health
  // checks can detect stalled VSync ticks even while frames continue to latch.
  zx::time_monotonic last_vsync_tick_time() const { return last_vsync_tick_time_; }
  std::optional<WireConfigStamp> last_latched_config_stamp_for_testing() const {
    return last_latched_config_stamp_;
  }
  void set_vsync_ticks_requested_since_for_testing(zx::time_monotonic t) {
    vsync_ticks_requested_since_ = t;
  }

  // Installs a single hardware VSync-edge listener invoked on the main thread from both
  // `OnConfigLatched()` and `OnVsync()` after interval estimation, `vsync_timing()` updates, and
  // all unordered latch/VSync callbacks have run (so presentation callbacks settle first). A
  // dedicated slot is used because callback maps have unspecified invocation order.
  //
  // Must be called on the main thread (same thread as `OnVsync()` / `OnConfigLatched()`). At most
  // one listener may be registered at a time; pass an empty callback to clear, and callers must
  // clear the callback (or stop event delivery) before destroying captured objects.
  using HardwareVsyncEdgeCallback = fit::function<void(zx::time_monotonic timestamp)>;
  void SetHardwareVsyncEdgeCallback(HardwareVsyncEdgeCallback callback);

  // Tracks the display's VSync interval and most recent display-sync timestamp
  // (`last_vsync_time()`), monotonically updated by both `OnVsync()` and `OnConfigLatched()`.
  //
  // In `kContinuous` mode (fixed-rate displays), continuous hardware ticks keep
  // `last_vsync_time()` fresh within one refresh period and keep `vsync_interval()` continuously
  // smoothed via `FixedRateVsyncEstimator`. In `kOnDemand` mode (VRR displays), `last_vsync_time()`
  // may be arbitrarily stale while idle, while both `OnConfigLatched()` and `OnVsync()` feed
  // `VrrVsyncEstimator` to track TE-grid oscillator drift without continuous idle ticks.
  std::shared_ptr<const scheduling::VsyncTiming> vsync_timing() const { return vsync_timing_; }

  // Claiming a display means that no other display renderer can use it.
  bool is_claimed() const { return claimed_; }
  void Claim();
  void Unclaim();

  // Sets the device_pixel ratio that should be used for this specific display.
  //
  // Called on a `FlatlandDisplay` thread while the main thread uses this object, so it must only
  // touch the atomic `device_pixel_ratio_`.
  void set_device_pixel_ratio(const glm::vec2& device_pixel_ratio) {
    device_pixel_ratio_.store(device_pixel_ratio);
  }

  const WireDisplayMode& Mode() const { return mode_; }

  // The display's ID in the context of the `DisplayManager`'s `DisplayController`.
  display::DisplayId display_id() const { return display_id_; }
  const WireDisplayMode& mode() const { return mode_; }
  uint32_t width_in_px() const { return mode_.active_area.width; }
  uint32_t height_in_px() const { return mode_.active_area.height; }
  uint32_t width_in_mm() const { return width_in_mm_; }
  uint32_t height_in_mm() const { return height_in_mm_; }

  glm::vec2 device_pixel_ratio() const { return device_pixel_ratio_.load(); }

  const std::vector<fuchsia_images2::PixelFormat>& pixel_formats() const { return pixel_formats_; }

  uint32_t maximum_refresh_rate_in_millihertz() const { return mode_.refresh_rate_millihertz; }

  zx::duration vsync_period() const { return vsync_period_; }

  const std::optional<fuchsia_ui_display_singleton::VrrConfig>& vrr_config() const {
    return vrr_config_;
  }

  uint32_t max_layer_count() const { return max_layer_count_; }

  // Event signaled by `DisplayManager` and `ViewTree` when ownership changes.
  // This event backs Scenic's `fuchsia.ui.input.internal.InputOwnership` API
  // (and legacy `fuchsia.ui.composition.internal.DisplayOwnership`).
  const zx::event& ownership_event() const { return ownership_event_; }
  void set_ownership_event_for_testing(zx::event event) { ownership_event_ = std::move(event); }

  // Called by `DisplayManager`, non-test users of `Display` should probably not call this.
  void OnVsync(zx::time_monotonic timestamp);
  void OnConfigLatched(zx::time_monotonic timestamp, WireConfigStamp latched_config_stamp);

  fxl::WeakPtr<Display> GetWeakPtr() { return weak_factory_.GetWeakPtr(); }

 protected:
  std::shared_ptr<scheduling::VsyncTiming> vsync_timing_;

 private:
  void UpdateVsyncEnabledRequest();
  void UpdateVrrVsyncInterval(zx::time_monotonic timestamp,
                              std::optional<zx::time_monotonic>& baseline);

  CallbackId next_callback_id_ = 0;
  std::unordered_map<CallbackId, VsyncCallback> vsync_callbacks_;
  std::unordered_map<CallbackId, ConfigLatchedCallback> config_latched_callbacks_;
  HardwareVsyncEdgeCallback hardware_vsync_edge_callback_;
  VsyncEnabledRequester vsync_enabled_requester_;
  // Last value sent to `vsync_enabled_requester_` (distinct from `vsync_ticks_requested_` so
  // `SetVsyncEnabledRequester()` resets this to `std::nullopt` and always emits the initial
  // split-mode opt-in call, including `SetVsyncEnabled(false)` in `kOnDemand` mode where
  // `vsync_ticks_requested_` is already `false`).
  std::optional<bool> last_requested_vsync_enabled_;
  // Separate baselines for VRR `VrrVsyncEstimator` so a small hardware phase offset between
  // `OnVsync2` ticks and `OnConfigLatched` events never biases cross-stream interval deltas.
  std::optional<zx::time_monotonic> last_vrr_tick_time_;
  std::optional<zx::time_monotonic> last_vrr_latch_time_;
  // Baseline for fixed-rate `FixedRateVsyncEstimator`: isolates fixed-rate `OnVsync2` intervals
  // from `OnConfigLatched()` updates to `last_vsync_time()` and avoids a `timestamp - 0` delta on
  // the first tick.
  std::optional<zx::time_monotonic> vsync_interval_baseline_;
  // Latest `OnVsync()` (`OnVsync2`) tick timestamp only (never updated by `OnConfigLatched()`).
  zx::time_monotonic last_vsync_tick_time_ = zx::time_monotonic::infinite_past();
  std::optional<WireConfigStamp> last_latched_config_stamp_;

  const display::DisplayId display_id_;
  const WireDisplayMode mode_;
  const uint32_t width_in_mm_;
  const uint32_t height_in_mm_;
  const uint32_t max_layer_count_;
  const zx::duration vsync_period_;
  const std::optional<fuchsia_ui_display_singleton::VrrConfig> vrr_config_;
  const VsyncTickMode vsync_tick_mode_;
  // Current logical VSync tick demand (`vsync_tick_mode_ == kContinuous ||
  // !vsync_callbacks_.empty()`), tracked independently of whether a requester is installed or has
  // been notified.
  bool vsync_ticks_requested_ = false;
  // Updated on `false -> true` transitions of `vsync_ticks_requested_` (and initialized to
  // construction time in `kContinuous` mode); stale when `vsync_ticks_requested_` is `false`.
  zx::time_monotonic vsync_ticks_requested_since_ = zx::time_monotonic::infinite_past();
  const std::unique_ptr<VsyncIntervalEstimator> vsync_interval_estimator_;
  // `device_pixel_ratio_` may be written from `FlatlandDisplay` thread and read by
  // `SingletonDisplay` service running on the main thread.
  std::atomic<glm::vec2> device_pixel_ratio_;
  zx::event ownership_event_;
  std::vector<fuchsia_images2::PixelFormat> pixel_formats_;

  bool claimed_ = false;

  fxl::WeakPtrFactory<Display> weak_factory_{this};

  FXL_DISALLOW_COPY_AND_ASSIGN(Display);
};

}  // namespace display

#endif  // SRC_UI_SCENIC_LIB_DISPLAY_DISPLAY_H_
