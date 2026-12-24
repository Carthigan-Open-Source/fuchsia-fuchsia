// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/graphics/display/drivers/coordinator/vsync-monitor.h"

#include <lib/driver/logging/cpp/logger.h>
#include <lib/fpromise/promise.h>
#include <lib/inspect/cpp/inspect.h>
#include <lib/zx/clock.h>
#include <lib/zx/result.h>
#include <lib/zx/time.h>
#include <zircon/assert.h>

#include <algorithm>
#include <atomic>
#include <cstdint>
#include <optional>
#include <utility>

#include "src/graphics/display/lib/api-types/cpp/display-id.h"
#include "src/graphics/display/lib/api-types/cpp/driver-config-stamp.h"

namespace display_coordinator {

namespace {

// vsync delivery is considered to be stalled if at least this amount of time
// has elapsed since vsync was last observed.
constexpr zx::duration kVsyncStallThreshold = zx::sec(10);
constexpr zx::duration kVsyncMonitorInterval = kVsyncStallThreshold / 2;

// A submitted configuration is considered stalled if the engine has not
// reported it latched within this threshold.
constexpr zx::duration kLatchStallThreshold = zx::sec(10);

// Scale for the `vsync_frequency_hz` histogram: 1 Hz buckets covering
// [0 Hz, 140 Hz).
//
// A 1 Hz linear bucket size accurately resolves LTPO low-power refresh rates
// (1 Hz, 10 Hz, 24 Hz, 30 Hz) as well as standard and high refresh rates
// (60 Hz, 90 Hz, 120 Hz).
constexpr uint64_t kVsyncFrequencyHistogramFloorHz = 0;
constexpr uint64_t kVsyncFrequencyHistogramStepHz = 1;
constexpr size_t kVsyncFrequencyHistogramBucketCount = 140;

// Scale for the `vsync_jitter_us` histogram: 250 us buckets covering
// [-10 ms, +10 ms).
//
// The range brackets the two interesting failure modes - a display refreshing
// at twice the committed rate (-8.33 ms at 60 Hz) and a display refreshing at
// half the committed rate (+8.33 ms at 120 Hz). The resolution keeps a healthy
// display within a couple of buckets around zero.
constexpr int64_t kVsyncJitterHistogramFloorUs = -10'000;
constexpr int64_t kVsyncJitterHistogramStepUs = 250;
constexpr size_t kVsyncJitterHistogramBucketCount = 80;

}  // namespace

VsyncMonitor::VsyncMonitor(inspect::Node inspect_root, async_dispatcher_t* dispatcher)
    : inspect_root_(std::move(inspect_root)),
      last_vsync_ns_property_(inspect_root_.CreateUint("last_vsync_timestamp_ns", 0)),
      last_vsync_timestamp_mono_ns_property_(
          inspect_root_.CreateUint("last_vsync_timestamp_mono_ns", 0)),
      last_vsync_timestamp_approximate_boot_ns_property_(
          inspect_root_.CreateUint("last_vsync_timestamp_approximate_boot_ns", 0)),
      last_vsync_interval_ns_property_(inspect_root_.CreateUint("last_vsync_interval_ns", 0)),
      last_vsync_interval_mono_ns_property_(
          inspect_root_.CreateUint("last_vsync_interval_mono_ns", 0)),
      last_vsync_interval_boot_ns_property_(
          inspect_root_.CreateUint("last_vsync_interval_boot_ns", 0)),
      last_vsync_config_stamp_property_(inspect_root_.CreateUint(
          "last_vsync_config_stamp", display::kInvalidDriverConfigStamp.value())),
      vsync_count_property_(inspect_root_.CreateUint("vsync_count", 0)),
      expected_vsync_interval_ns_property_(
          inspect_root_.CreateUint("expected_vsync_interval_ns", 0)),
      last_vsync_jitter_ns_property_(inspect_root_.CreateInt("last_vsync_jitter_ns", 0)),
      vsync_frequency_hz_histogram_(inspect_root_.CreateLinearUintHistogram(
          "vsync_frequency_hz", kVsyncFrequencyHistogramFloorHz, kVsyncFrequencyHistogramStepHz,
          kVsyncFrequencyHistogramBucketCount)),
      vsync_jitter_us_histogram_(inspect_root_.CreateLinearIntHistogram(
          "vsync_jitter_us", kVsyncJitterHistogramFloorUs, kVsyncJitterHistogramStepUs,
          kVsyncJitterHistogramBucketCount)),
      time_since_last_vsync_sampled_ns_property_(
          inspect_root_.CreateUint("time_since_last_vsync_sampled_ns", 0)),
      vsync_stalls_detected_(inspect_root_.CreateUint("vsync_stalls", 0)),
      vsync_expected_property_(inspect_root_.CreateBool("vsync_expected", vsync_expected_)),
      latch_stalls_detected_(inspect_root_.CreateUint("latch_stalls", 0)),
      dispatcher_(*dispatcher) {
  ZX_DEBUG_ASSERT(dispatcher != nullptr);

  // `time_since_last_vsync_ns` is only meaningful when it is computed at the
  // moment the inspect tree is read. The `UpdateStatistics()` snapshot of the
  // same value is kept as a fallback for readers that do not resolve lazy
  // values.
  live_values_ = inspect_root_.CreateLazyValues("live", [this] {
    inspect::Inspector inspector;
    inspector.GetRoot().CreateUint("time_since_last_vsync_ns", TimeSinceLastVsync().to_nsecs(),
                                   &inspector);
    return fpromise::make_ok_promise(std::move(inspector));
  });
}

VsyncMonitor::~VsyncMonitor() { Deinitialize(); }

zx::result<> VsyncMonitor::Initialize() {
  if (vsync_expected_) {
    zx_status_t post_status = updater_.PostDelayed(&dispatcher_, kVsyncMonitorInterval);
    if (post_status != ZX_OK) {
      fdf::error("Failed to schedule vsync monitor: {}", zx::make_result(post_status));
      return zx::error(post_status);
    }
  }
  initialized_ = true;
  EnsureLatchStallCheckerArmed();
  return zx::ok();
}

void VsyncMonitor::Deinitialize() {
  initialized_ = false;
  updater_.Cancel();
  latch_stall_checker_.Cancel();
}

void VsyncMonitor::SetMonotonicClockForTesting(
    fit::function<zx::time_monotonic()> monotonic_clock) {
  ZX_DEBUG_ASSERT(!initialized_);
  monotonic_clock_ = std::move(monotonic_clock);
}

zx::time_monotonic VsyncMonitor::NowMonotonic() const {
  return monotonic_clock_ ? monotonic_clock_() : zx::clock::get_monotonic();
}

void VsyncMonitor::SetVsyncExpected(bool expected) {
  if (expected == vsync_expected_) {
    return;
  }
  vsync_expected_ = expected;
  vsync_expected_property_.Set(expected);
  if (!expected) {
    vsync_stalled_ = false;
    updater_.Cancel();
    return;
  }

  stall_baseline_mono_ = NowMonotonic();
  // Clear `last_vsync_display_id_` so the first VSync after resuming does not
  // record the pause-spanning interval in the frequency/jitter histograms.
  last_vsync_display_id_ = display::kInvalidDisplayId;
  if (initialized_ && !updater_.is_pending()) {
    zx_status_t status = updater_.PostDelayed(&dispatcher_, kVsyncMonitorInterval);
    if (status != ZX_OK) {
      fdf::error("Failed to schedule vsync monitor: {}", zx::make_result(status));
    }
  }
}

zx::duration VsyncMonitor::TimeSinceLastVsync() const {
  const zx::time_monotonic last_vsync_timestamp_mono =
      last_vsync_timestamp_mono_.load(std::memory_order_relaxed);
  if (last_vsync_timestamp_mono.get() == 0) {
    // No Vsync event was observed yet.
    return zx::duration(0);
  }
  const zx::duration time_since_last_vsync = NowMonotonic() - last_vsync_timestamp_mono;
  return std::max(time_since_last_vsync, zx::duration(0));
}

void VsyncMonitor::UpdateStatistics() {
  if (!vsync_expected_) {
    return;
  }

  time_since_last_vsync_sampled_ns_property_.Set(TimeSinceLastVsync().to_nsecs());

  if (!vsync_stalled_) {
    zx::time_monotonic now = NowMonotonic();
    zx::time_monotonic baseline =
        std::max(last_vsync_timestamp_mono_.load(std::memory_order_relaxed), stall_baseline_mono_);
    zx::duration since_last_vsync = now - baseline;

    if (since_last_vsync > kVsyncStallThreshold) {
      vsync_stalled_ = true;
      ++vsync_stalls_count_;
      current_stall_start_boot_ = zx::clock::get_boot();
      vsync_stalls_detected_.Add(1);
    }
  }

  zx_status_t status = updater_.PostDelayed(&dispatcher_, kVsyncMonitorInterval);
  if (status != ZX_OK) {
    fdf::error("Failed to schedule vsync monitor: {}", zx::make_result(status));
  }
}

bool VsyncMonitor::has_stalled_latch() const {
  return std::ranges::any_of(pending_latches_, [](const auto& kv) { return kv.second.stalled; });
}

namespace {

bool IsLatchMonitoringPausedPowerMode(display::PowerMode power_mode) {
  return power_mode == display::PowerMode::kOff || power_mode == display::PowerMode::kDozeSuspend;
}

}  // namespace

void VsyncMonitor::OnConfigSubmitted(display::DisplayId display_id,
                                     display::DriverConfigStamp driver_config_stamp) {
  auto [it, inserted] =
      pending_latches_.try_emplace(display_id, PendingLatchState{
                                                   .wait_start_mono = NowMonotonic(),
                                                   .latest_submitted_stamp = driver_config_stamp,
                                                   .stalled = false,
                                               });
  if (!inserted && driver_config_stamp > it->second.latest_submitted_stamp) {
    it->second.latest_submitted_stamp = driver_config_stamp;
  }
  if (inserted && !latch_monitoring_paused_displays_.contains(display_id)) {
    EnsureLatchStallCheckerArmed();
  }
}

void VsyncMonitor::OnConfigLatched(display::DisplayId display_id,
                                   display::DriverConfigStamp driver_config_stamp) {
  auto it = pending_latches_.find(display_id);
  if (it == pending_latches_.end()) {
    return;
  }
  if (driver_config_stamp >= it->second.latest_submitted_stamp) {
    pending_latches_.erase(it);
    // Use lazy disarming across active frames to avoid cancelling and
    // re-posting `latch_stall_checker_` on every presented frame. If no new
    // configs arrive, `CheckLatchStalls()` runs at most once within
    // `kLatchStallThreshold` and leaves zero timers armed.
    return;
  }

  // Progress was made on an earlier submitted config; give the newer
  // in-flight config a fresh stall window.
  it->second.wait_start_mono = NowMonotonic();
  it->second.stalled = false;
  if (!latch_monitoring_paused_displays_.contains(display_id)) {
    EnsureLatchStallCheckerArmed();
  }
}

void VsyncMonitor::OnDisplayPowerModeChanged(display::DisplayId display_id,
                                             display::PowerMode power_mode) {
  if (IsLatchMonitoringPausedPowerMode(power_mode)) {
    latch_monitoring_paused_displays_.insert(display_id);
    if (auto it = pending_latches_.find(display_id); it != pending_latches_.end()) {
      it->second.stalled = false;
    }
    if (!HasActivePendingLatch()) {
      latch_stall_checker_.Cancel();
    }
    return;
  }

  const bool was_paused = latch_monitoring_paused_displays_.erase(display_id) > 0;
  if (was_paused) {
    if (auto it = pending_latches_.find(display_id); it != pending_latches_.end()) {
      // Give any config committed before or during `kOff`/`kDozeSuspend` a
      // fresh stall window once the display resumes active latching.
      it->second.wait_start_mono = NowMonotonic();
      it->second.stalled = false;
      EnsureLatchStallCheckerArmed();
    }
  }
}

void VsyncMonitor::OnDisplayRemoved(display::DisplayId display_id) {
  latch_monitoring_paused_displays_.erase(display_id);
  if (pending_latches_.erase(display_id) > 0 && !HasActivePendingLatch()) {
    latch_stall_checker_.Cancel();
  }
}

bool VsyncMonitor::HasActivePendingLatch() const {
  return std::ranges::any_of(pending_latches_, [this](const auto& kv) {
    return !kv.second.stalled && !latch_monitoring_paused_displays_.contains(kv.first);
  });
}

void VsyncMonitor::CheckLatchStalls() {
  const zx::time_monotonic now = NowMonotonic();
  for (auto& [display_id, state] : pending_latches_) {
    if (latch_monitoring_paused_displays_.contains(display_id)) {
      continue;
    }
    if (!state.stalled && (now - state.wait_start_mono) >= kLatchStallThreshold) {
      state.stalled = true;
      ++latch_stalls_count_;
      latch_stalls_detected_.Add(1);
      fdf::error("Display {} config latch stalled for {} ms (latest submitted driver stamp: {})",
                 display_id.value(), (now - state.wait_start_mono).to_msecs(),
                 state.latest_submitted_stamp.value());
    }
  }
  EnsureLatchStallCheckerArmed();
}

void VsyncMonitor::EnsureLatchStallCheckerArmed() {
  // Any new or reset `now + kLatchStallThreshold` deadline is never earlier
  // than an already-armed timer on a monotonic clock, so skip posting while
  // `latch_stall_checker_` is pending; `CheckLatchStalls()` will re-arm for
  // any remaining duration when it wakes.
  if (!initialized_ || latch_stall_checker_.is_pending()) {
    return;
  }
  std::optional<zx::time_monotonic> earliest_deadline;
  for (const auto& [display_id, state] : pending_latches_) {
    if (state.stalled || latch_monitoring_paused_displays_.contains(display_id)) {
      continue;
    }
    const zx::time_monotonic deadline = state.wait_start_mono + kLatchStallThreshold;
    if (!earliest_deadline.has_value() || deadline < *earliest_deadline) {
      earliest_deadline = deadline;
    }
  }
  if (!earliest_deadline.has_value()) {
    return;
  }
  const zx::duration delay = std::max(*earliest_deadline - NowMonotonic(), zx::duration(0));
  zx_status_t status = latch_stall_checker_.PostDelayed(&dispatcher_, delay);
  if (status != ZX_OK) {
    fdf::error("Failed to schedule latch stall checker: {}", zx::make_result(status));
  }
}

void VsyncMonitor::OnVsync(display::DisplayId display_id, zx::time_monotonic vsync_timestamp_mono,
                           zx::time_boot vsync_timestamp_approximate_boot,
                           display::DriverConfigStamp vsync_config_stamp,
                           std::optional<zx::duration> expected_vsync_interval) {
  last_vsync_ns_property_.Set(vsync_timestamp_mono.get());
  last_vsync_timestamp_mono_ns_property_.Set(vsync_timestamp_mono.get());
  last_vsync_timestamp_approximate_boot_ns_property_.Set(vsync_timestamp_approximate_boot.get());

  const zx::time_monotonic previous_vsync_timestamp_mono =
      last_vsync_timestamp_mono_.load(std::memory_order_relaxed);

  zx::duration vsync_interval_duration_mono = vsync_timestamp_mono - previous_vsync_timestamp_mono;
  last_vsync_interval_ns_property_.Set(vsync_interval_duration_mono.to_nsecs());
  last_vsync_interval_mono_ns_property_.Set(vsync_interval_duration_mono.to_nsecs());
  last_vsync_config_stamp_property_.Set(vsync_config_stamp.value());

  zx::duration vsync_interval_duration_boot =
      vsync_timestamp_approximate_boot - last_vsync_timestamp_boot_.load(std::memory_order_relaxed);
  last_vsync_interval_boot_ns_property_.Set(vsync_interval_duration_boot.to_nsecs());

  vsync_count_property_.Add(1);
  ++vsync_count_;

  // The first Vsync event has no predecessor to be measured against, and an
  // interval that spans two displays does not describe either display.
  const bool vsync_interval_is_meaningful =
      previous_vsync_timestamp_mono.get() != 0 && display_id == last_vsync_display_id_;
  const int64_t interval_ns = vsync_interval_duration_mono.to_nsecs();
  if (vsync_interval_is_meaningful && interval_ns > 0) {
    static constexpr int64_t kNanosPerSecond = 1'000'000'000;
    const uint64_t vsync_frequency_hz =
        static_cast<uint64_t>((kNanosPerSecond + (interval_ns / 2)) / interval_ns);
    vsync_frequency_hz_histogram_.Insert(vsync_frequency_hz);

    if (expected_vsync_interval.has_value()) {
      const zx::duration vsync_jitter = vsync_interval_duration_mono - *expected_vsync_interval;
      last_vsync_jitter_ns_property_.Set(vsync_jitter.to_nsecs());
      vsync_jitter_us_histogram_.Insert(vsync_jitter.to_usecs());
    }
  }

  expected_vsync_interval_ns_property_.Set(
      expected_vsync_interval.has_value()
          ? static_cast<uint64_t>(expected_vsync_interval->to_nsecs())
          : 0);
  time_since_last_vsync_sampled_ns_property_.Set(0);

  last_vsync_display_id_ = display_id;
  last_vsync_timestamp_mono_.store(vsync_timestamp_mono);
  last_vsync_timestamp_boot_.store(vsync_timestamp_approximate_boot);
  vsync_stalled_ = false;
}

}  // namespace display_coordinator
