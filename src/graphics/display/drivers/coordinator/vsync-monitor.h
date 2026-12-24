// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_GRAPHICS_DISPLAY_DRIVERS_COORDINATOR_VSYNC_MONITOR_H_
#define SRC_GRAPHICS_DISPLAY_DRIVERS_COORDINATOR_VSYNC_MONITOR_H_

#include <lib/async/cpp/task.h>
#include <lib/fit/function.h>
#include <lib/inspect/cpp/inspect.h>
#include <lib/zx/result.h>
#include <lib/zx/time.h>

#include <atomic>
#include <optional>
#include <unordered_map>
#include <unordered_set>

#include "src/graphics/display/lib/api-types/cpp/display-id.h"
#include "src/graphics/display/lib/api-types/cpp/driver-config-stamp.h"
#include "src/graphics/display/lib/api-types/cpp/power-mode.h"

namespace display_coordinator {

// Maintains statistics about Vsync timing, refresh frequency, jitter, and stalls.
//
// Frequency and jitter statistics are computed from the time interval between
// consecutive Vsync events originating from the same display. If no display mode
// has been committed to the display engine yet, only the Vsync frequency is
// recorded in the histogram and jitter is omitted.
class VsyncMonitor {
 public:
  // `dispatcher` must be non-null and must outlive the `VsyncMonitor`
  // instance.
  explicit VsyncMonitor(inspect::Node inspect_root, async_dispatcher_t* dispatcher);

  VsyncMonitor(const VsyncMonitor&) = delete;
  VsyncMonitor(VsyncMonitor&&) = delete;
  VsyncMonitor& operator=(const VsyncMonitor&) = delete;
  VsyncMonitor& operator=(VsyncMonitor&&) = delete;

  ~VsyncMonitor();

  // Initialization code not suitable for the constructor.
  zx::result<> Initialize();

  void Deinitialize();

  // Called when a display engine driver sends a Vsync event.
  //
  // `expected_vsync_interval` is nullopt if no display mode has been committed
  // to the engine yet (for example, when the display was initialized by the
  // bootloader before the display coordinator started).
  void OnVsync(display::DisplayId display_id, zx::time_monotonic vsync_timestamp_mono,
               zx::time_boot vsync_timestamp_boot_aproximate,
               display::DriverConfigStamp vsync_config_stamp,
               std::optional<zx::duration> expected_vsync_interval);

  // Pauses stall detection while no display is expected to produce VSync events
  // (for example, when zero displays are attached, or when all attached
  // displays on migrated engines have Engine.SetVsyncEnabled(false)).
  //
  // `is_vsync_expected()` defaults to `true`. `SetVsyncExpected()` may be
  // called before `Initialize()` (for example, `SetVsyncExpected(false)` when
  // no displays are attached yet so `Initialize()` starts paused).
  //
  // On true -> false: any active stall is cleared and the periodic stall
  // updater is cancelled.
  //
  // On false -> true: the stall baseline is reset to now, the periodic updater
  // is started (if initialized), and the first VSync interval after resuming is
  // not recorded in the histograms.
  //
  // Idempotent. Must be called on `dispatcher_`.
  void SetVsyncExpected(bool expected);
  bool is_vsync_expected() const { return vsync_expected_; }

  // Tracks submitted configurations that have not yet been reported as latched
  // by split-VSync display engines (`is_split_vsync_supported == true`).
  // Detects stalled config latches even when hardware VSync ticks are disabled
  // (`SetVsyncExpected(false)`).
  //
  // Uses lazy disarming across active frames so `CheckLatchStalls()` wakes at
  // most once per 10 s while animating; after the last latch, at most one
  // <= 10 s trailing check runs and leaves zero timers armed. `Deinitialize()`,
  // power-off (`kOff`/`kDozeSuspend`), and `OnDisplayRemoved()` cancel the
  // timer immediately when no active pending latches remain.
  //
  // Must be called on `dispatcher_`.
  void OnConfigSubmitted(display::DisplayId display_id,
                         display::DriverConfigStamp driver_config_stamp);
  void OnConfigLatched(display::DisplayId display_id,
                       display::DriverConfigStamp driver_config_stamp);
  void OnDisplayPowerModeChanged(display::DisplayId display_id, display::PowerMode power_mode);
  void OnDisplayRemoved(display::DisplayId display_id);

  // Overrides the monotonic clock source used in unit tests.
  //
  // `monotonic_clock_` is read both on `dispatcher_` (for stall detection) and
  // cross-thread by `TimeSinceLastVsync()` from the `live` Inspect lazy node.
  // Must only be called before `Initialize()` and before any Inspect reads.
  void SetMonotonicClockForTesting(fit::function<zx::time_monotonic()> monotonic_clock);

  bool is_vsync_stalled() const { return vsync_stalled_; }
  uint64_t vsync_stalls_count() const { return vsync_stalls_count_; }
  uint64_t latch_stalls_count() const { return latch_stalls_count_; }
  bool has_stalled_latch() const;
  size_t pending_latch_count() const { return pending_latches_.size(); }
  bool has_pending_latch(display::DisplayId display_id) const {
    return pending_latches_.contains(display_id);
  }
  bool is_latch_monitoring_paused(display::DisplayId display_id) const {
    return latch_monitoring_paused_displays_.contains(display_id);
  }
  uint64_t vsync_count() const { return vsync_count_; }
  zx::time_boot current_stall_start_boot() const { return current_stall_start_boot_; }

 private:
  zx::time_monotonic NowMonotonic() const;
  // The time elapsed since the last observed Vsync event.
  //
  // Returns a zero duration if no Vsync event was observed yet.
  //
  // Safe to call from any thread.
  zx::duration TimeSinceLastVsync() const;

  // Periodically reads `last_vsync_timestamp_` and increments
  // `vsync_stalls_detected_` if no vsync has been observed in a given time
  // period.
  void UpdateStatistics();

  // Checks pending unlatched configs against the latch stall threshold and
  // re-arms `latch_stall_checker_` for the earliest remaining deadline.
  void CheckLatchStalls();
  bool HasActivePendingLatch() const;
  void EnsureLatchStallCheckerArmed();

  struct PendingLatchState {
    zx::time_monotonic wait_start_mono;
    display::DriverConfigStamp latest_submitted_stamp;
    bool stalled = false;
  };

  std::atomic<zx::time_monotonic> last_vsync_timestamp_mono_;
  std::atomic<zx::time_boot> last_vsync_timestamp_boot_;

  // Declared before `live_values_` so `~VsyncMonitor()` cancels and synchronizes
  // the Inspect lazy node before destroying `monotonic_clock_`.
  fit::function<zx::time_monotonic()> monotonic_clock_;

  // The display that generated the most recent Vsync event.
  //
  // Used to avoid measuring an interval between Vsync events that come from
  // two different displays. Also reset to `kInvalidDisplayId` when resuming
  // after a pause in `SetVsyncExpected(true)` so the pause-spanning interval
  // is not recorded in histograms.
  display::DisplayId last_vsync_display_id_ = display::kInvalidDisplayId;

  inspect::Node inspect_root_;
  // TODO(b/475953032): Remove once it is no longer used.
  inspect::UintProperty last_vsync_ns_property_;
  inspect::UintProperty last_vsync_timestamp_mono_ns_property_;
  // TODO(b/475953032): The exact boot timestamp is not plumbed in yet.
  inspect::UintProperty last_vsync_timestamp_approximate_boot_ns_property_;
  // TODO(b/475953032): Remove once it is no longer used.
  inspect::UintProperty last_vsync_interval_ns_property_;
  inspect::UintProperty last_vsync_interval_mono_ns_property_;
  inspect::UintProperty last_vsync_interval_boot_ns_property_;
  inspect::UintProperty last_vsync_config_stamp_property_;

  // The number of Vsync events observed. Denominator for the histograms below.
  inspect::UintProperty vsync_count_property_;

  // The Vsync interval implied by the committed display mode. Zero if unknown.
  inspect::UintProperty expected_vsync_interval_ns_property_;

  // Negative iff the last Vsync event arrived earlier than the interval implied
  // by the committed display mode.
  inspect::IntProperty last_vsync_jitter_ns_property_;

  // Distribution of instantaneous Vsync refresh frequencies in Hz, rounded to
  // the nearest integer Hz.
  inspect::LinearUintHistogram vsync_frequency_hz_histogram_;

  // Distribution of the deltas between the observed Vsync intervals and the
  // interval implied by the committed display mode.
  inspect::LinearIntHistogram vsync_jitter_us_histogram_;

  // A snapshot of the time elapsed since the last Vsync event, refreshed
  // whenever Vsync delivery is checked for stalls.
  //
  // `time_since_last_vsync_ns`, which is computed when the inspect tree is
  // read, is more accurate. This property is a fallback for readers that do not
  // resolve lazy values.
  inspect::UintProperty time_since_last_vsync_sampled_ns_property_;

  // Publishes the values that must be computed when the inspect tree is read.
  inspect::LazyNode live_values_;

  // Fields that track VSync count and stall episodes. Accessed exclusively on
  // `dispatcher_` (only `last_vsync_timestamp_mono_` and `monotonic_clock_`
  // are read cross-thread by `TimeSinceLastVsync()` from the `live` Inspect
  // lazy node; see `SetMonotonicClockForTesting()`).
  bool vsync_expected_ = true;
  bool initialized_ = false;
  zx::time_monotonic stall_baseline_mono_{};
  bool vsync_stalled_ = false;
  uint64_t vsync_stalls_count_ = 0;
  zx::time_boot current_stall_start_boot_{zx::time_boot::infinite_past()};
  uint64_t vsync_count_ = 0;
  inspect::UintProperty vsync_stalls_detected_;
  inspect::BoolProperty vsync_expected_property_;

  // Per-display latch stall tracking (accessed exclusively on `dispatcher_`).
  std::unordered_map<display::DisplayId, PendingLatchState> pending_latches_;
  std::unordered_set<display::DisplayId> latch_monitoring_paused_displays_;
  uint64_t latch_stalls_count_ = 0;
  inspect::UintProperty latch_stalls_detected_;

  async_dispatcher_t& dispatcher_;
  async::TaskClosureMethod<VsyncMonitor, &VsyncMonitor::UpdateStatistics> updater_{this};
  async::TaskClosureMethod<VsyncMonitor, &VsyncMonitor::CheckLatchStalls> latch_stall_checker_{
      this};
};

}  // namespace display_coordinator

#endif  // SRC_GRAPHICS_DISPLAY_DRIVERS_COORDINATOR_VSYNC_MONITOR_H_
