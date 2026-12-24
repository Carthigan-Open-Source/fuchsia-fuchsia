// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/graphics/display/drivers/coordinator/vsync-monitor.h"

#include <lib/async-testing/test_loop.h>
#include <lib/driver/testing/cpp/scoped_global_logger.h>
#include <lib/fpromise/single_threaded_executor.h>
#include <lib/inspect/cpp/hierarchy.h>
#include <lib/inspect/cpp/inspect.h>
#include <lib/inspect/cpp/reader.h>
#include <lib/zx/clock.h>
#include <lib/zx/time.h>

#include <cstdint>
#include <optional>
#include <utility>

#include <gtest/gtest.h>

#include "src/graphics/display/lib/api-types/cpp/display-id.h"
#include "src/graphics/display/lib/api-types/cpp/driver-config-stamp.h"

namespace display_coordinator {

namespace {

constexpr display::DisplayId kDisplayId(1);
constexpr display::DisplayId kOtherDisplayId(2);

// The Vsync interval of a 1 Hz LTPO display mode.
constexpr zx::duration kVsyncInterval1Hz = zx::sec(1);

// The Vsync interval of a 60 Hz display mode.
constexpr zx::duration kVsyncInterval60Hz = zx::nsec(16'666'666);

// The Vsync interval of a 120 Hz display mode.
constexpr zx::duration kVsyncInterval120Hz = zx::nsec(8'333'333);

// The count in the histogram bucket that `value` falls into.
//
// Returns zero if `histogram` has no bucket covering `value`.
template <typename ArrayValue>
typename ArrayValue::value_type BucketCount(const ArrayValue& histogram,
                                            typename ArrayValue::value_type value) {
  for (const auto& bucket : histogram.GetBuckets()) {
    if (value >= bucket.floor && value < bucket.upper_limit) {
      return bucket.count;
    }
  }
  return 0;
}

// The sum of the counts in all the buckets of `histogram`.
template <typename ArrayValue>
typename ArrayValue::value_type TotalCount(const ArrayValue& histogram) {
  typename ArrayValue::value_type total = 0;
  for (const auto& bucket : histogram.GetBuckets()) {
    total += bucket.count;
  }
  return total;
}

class VsyncMonitorTest : public ::testing::Test {
 public:
  void SetUp() override {
    vsync_monitor_.emplace(inspector_.GetRoot().CreateChild("vsync_monitor"),
                           test_loop_.dispatcher());
  }

 protected:
  // Reports a Vsync event on `kDisplayId` with an expected interval of 60 Hz.
  void ReportVsync(zx::time_monotonic timestamp_mono) {
    ReportVsync(kDisplayId, timestamp_mono, kVsyncInterval60Hz);
  }

  void ReportVsync(display::DisplayId display_id, zx::time_monotonic timestamp_mono,
                   std::optional<zx::duration> expected_vsync_interval) {
    vsync_monitor_->OnVsync(display_id, timestamp_mono, zx::time_boot(timestamp_mono.get()),
                            display::DriverConfigStamp(1), expected_vsync_interval);
  }

  // The `vsync_monitor` node, snapshotted from the inspect tree.
  //
  // The returned reference is invalidated by the next call to this method.
  const inspect::NodeValue& ReadVsyncMonitorNode() {
    fpromise::result<inspect::Hierarchy> hierarchy_result =
        fpromise::run_single_threaded(inspect::ReadFromInspector(inspector_));
    ZX_ASSERT(hierarchy_result.is_ok());
    hierarchy_ = hierarchy_result.take_value();

    const inspect::Hierarchy* vsync_monitor = hierarchy_.GetByPath({"vsync_monitor"});
    ZX_ASSERT(vsync_monitor != nullptr);
    return vsync_monitor->node();
  }

  template <typename PropertyValue>
  const PropertyValue& ReadProperty(const char* name) {
    const PropertyValue* property = ReadVsyncMonitorNode().get_property<PropertyValue>(name);
    ZX_ASSERT_MSG(property != nullptr, "No inspect property named \"%s\"", name);
    return *property;
  }

  const inspect::UintArrayValue& ReadVsyncFrequencyHistogram() {
    return ReadProperty<inspect::UintArrayValue>("vsync_frequency_hz");
  }

  const inspect::IntArrayValue& ReadVsyncJitterHistogram() {
    return ReadProperty<inspect::IntArrayValue>("vsync_jitter_us");
  }

  uint64_t ReadUintProperty(const char* name) {
    return ReadProperty<inspect::UintPropertyValue>(name).value();
  }

  int64_t ReadIntProperty(const char* name) {
    return ReadProperty<inspect::IntPropertyValue>(name).value();
  }

  fdf_testing::ScopedGlobalLogger logger_;
  async::TestLoop test_loop_;
  inspect::Inspector inspector_;
  std::optional<VsyncMonitor> vsync_monitor_;

 private:
  // Backs the references returned by `ReadVsyncMonitorNode()`.
  inspect::Hierarchy hierarchy_;
};

TEST_F(VsyncMonitorTest, HistogramsAreExposed) {
  EXPECT_EQ(inspect::ArrayDisplayFormat::kLinearHistogram,
            ReadVsyncFrequencyHistogram().GetDisplayFormat());
  EXPECT_EQ(inspect::ArrayDisplayFormat::kLinearHistogram,
            ReadVsyncJitterHistogram().GetDisplayFormat());
}

TEST_F(VsyncMonitorTest, FirstVsyncIsNotRecordedInHistograms) {
  ReportVsync(zx::time_monotonic(zx::sec(1).get()));

  EXPECT_EQ(1u, ReadUintProperty("vsync_count"));
  EXPECT_EQ(0u, TotalCount(ReadVsyncFrequencyHistogram()));
  EXPECT_EQ(0, TotalCount(ReadVsyncJitterHistogram()));
}

TEST_F(VsyncMonitorTest, VsyncFrequenciesAreRecorded) {
  zx::time_monotonic timestamp_mono(zx::sec(1).get());
  for (int i = 0; i < 5; ++i) {
    ReportVsync(timestamp_mono);
    timestamp_mono += kVsyncInterval60Hz;
  }

  EXPECT_EQ(5u, ReadUintProperty("vsync_count"));

  // The first Vsync event does not produce an interval.
  const inspect::UintArrayValue& vsync_frequency_histogram = ReadVsyncFrequencyHistogram();
  EXPECT_EQ(4u, TotalCount(vsync_frequency_histogram));
  EXPECT_EQ(4u, BucketCount(vsync_frequency_histogram, uint64_t{60}));
}

TEST_F(VsyncMonitorTest, Ltpo1HzFrequencyIsRecorded) {
  zx::time_monotonic timestamp_mono(zx::sec(1).get());
  for (int i = 0; i < 4; ++i) {
    ReportVsync(kDisplayId, timestamp_mono, kVsyncInterval1Hz);
    timestamp_mono += kVsyncInterval1Hz;
  }

  const inspect::UintArrayValue& vsync_frequency_histogram = ReadVsyncFrequencyHistogram();
  EXPECT_EQ(3u, TotalCount(vsync_frequency_histogram));
  EXPECT_EQ(3u, BucketCount(vsync_frequency_histogram, uint64_t{1}));
}

TEST_F(VsyncMonitorTest, JitterIsZeroAtTheCommittedRefreshRate) {
  zx::time_monotonic timestamp_mono(zx::sec(1).get());
  for (int i = 0; i < 5; ++i) {
    ReportVsync(timestamp_mono);
    timestamp_mono += kVsyncInterval60Hz;
  }

  {
    const inspect::IntArrayValue& vsync_jitter_histogram = ReadVsyncJitterHistogram();
    EXPECT_EQ(4, TotalCount(vsync_jitter_histogram));
    EXPECT_EQ(4, BucketCount(vsync_jitter_histogram, int64_t{0}));
  }

  EXPECT_EQ(static_cast<uint64_t>(kVsyncInterval60Hz.to_nsecs()),
            ReadUintProperty("expected_vsync_interval_ns"));
  EXPECT_EQ(0, ReadIntProperty("last_vsync_jitter_ns"));
}

// Regression coverage for b/562145214, where a display committed to a 60 Hz
// mode refreshed at 120 Hz.
TEST_F(VsyncMonitorTest, JitterIsNegativeWhenRefreshingFasterThanCommittedMode) {
  zx::time_monotonic timestamp_mono(zx::sec(1).get());
  for (int i = 0; i < 5; ++i) {
    ReportVsync(kDisplayId, timestamp_mono, kVsyncInterval60Hz);
    timestamp_mono += kVsyncInterval120Hz;
  }

  {
    const inspect::IntArrayValue& vsync_jitter_histogram = ReadVsyncJitterHistogram();
    EXPECT_EQ(4, TotalCount(vsync_jitter_histogram));
    EXPECT_EQ(4, BucketCount(vsync_jitter_histogram, int64_t{-8'333}));
  }

  // The Vsync frequency is that of a 120 Hz display, while the expected
  // interval remains the one of the committed 60 Hz mode.
  EXPECT_EQ(4u, BucketCount(ReadVsyncFrequencyHistogram(), uint64_t{120}));
  EXPECT_EQ(static_cast<uint64_t>(kVsyncInterval60Hz.to_nsecs()),
            ReadUintProperty("expected_vsync_interval_ns"));
  EXPECT_LT(ReadIntProperty("last_vsync_jitter_ns"), 0);
}

TEST_F(VsyncMonitorTest, JitterIsNotRecordedWhenTheCommittedModeIsUnknown) {
  zx::time_monotonic timestamp_mono(zx::sec(1).get());
  for (int i = 0; i < 5; ++i) {
    ReportVsync(kDisplayId, timestamp_mono, std::nullopt);
    timestamp_mono += kVsyncInterval60Hz;
  }

  EXPECT_EQ(4u, TotalCount(ReadVsyncFrequencyHistogram()));
  EXPECT_EQ(0, TotalCount(ReadVsyncJitterHistogram()));
  EXPECT_EQ(0u, ReadUintProperty("expected_vsync_interval_ns"));
}

TEST_F(VsyncMonitorTest, IntervalsBetweenDifferentDisplaysAreNotRecorded) {
  zx::time_monotonic timestamp_mono(zx::sec(1).get());
  for (int i = 0; i < 5; ++i) {
    ReportVsync(i % 2 == 0 ? kDisplayId : kOtherDisplayId, timestamp_mono, kVsyncInterval60Hz);
    timestamp_mono += kVsyncInterval60Hz;
  }

  EXPECT_EQ(5u, ReadUintProperty("vsync_count"));
  EXPECT_EQ(0u, TotalCount(ReadVsyncFrequencyHistogram()));
  EXPECT_EQ(0, TotalCount(ReadVsyncJitterHistogram()));
}

TEST_F(VsyncMonitorTest, StalledVsyncDeliveryIsRecorded) {
  zx::time_monotonic timestamp_mono(zx::sec(1).get());
  ReportVsync(timestamp_mono);
  timestamp_mono += zx::sec(20);
  ReportVsync(timestamp_mono);

  // A 20-second stall has a rounded frequency of 0 Hz and lands in bucket 0.
  const inspect::UintArrayValue& vsync_frequency_histogram = ReadVsyncFrequencyHistogram();
  EXPECT_EQ(1u, TotalCount(vsync_frequency_histogram));
  EXPECT_EQ(1u, BucketCount(vsync_frequency_histogram, uint64_t{0}));
}

TEST_F(VsyncMonitorTest, TimeSinceLastVsyncIsComputedWhenInspectIsRead) {
  // No Vsync event was observed yet.
  EXPECT_EQ(0u, ReadUintProperty("time_since_last_vsync_ns"));

  ReportVsync(zx::clock::get_monotonic());
  const uint64_t time_since_last_vsync_ns = ReadUintProperty("time_since_last_vsync_ns");

  // The value is measured when the inspect tree is read, so it is positive but
  // much smaller than the Vsync stall threshold.
  EXPECT_GT(time_since_last_vsync_ns, 0u);
  EXPECT_LT(time_since_last_vsync_ns, static_cast<uint64_t>(zx::sec(10).to_nsecs()));
}

TEST_F(VsyncMonitorTest, PeriodicUpdaterContinuesAfterStallAndDetectsSubsequentStalls) {
  ASSERT_EQ(ZX_OK, vsync_monitor_->Initialize().status_value());
  EXPECT_FALSE(vsync_monitor_->is_vsync_stalled());
  EXPECT_EQ(0u, vsync_monitor_->vsync_stalls_count());
  EXPECT_EQ(zx::time_boot::infinite_past(), vsync_monitor_->current_stall_start_boot());

  // Report an old Vsync timestamp exceeding the 10-second stall threshold.
  ReportVsync(zx::clock::get_monotonic() - zx::sec(15));
  EXPECT_TRUE(test_loop_.RunFor(zx::sec(5)));
  EXPECT_TRUE(vsync_monitor_->is_vsync_stalled());
  EXPECT_EQ(1u, vsync_monitor_->vsync_stalls_count());
  EXPECT_EQ(1u, ReadUintProperty("vsync_stalls"));
  const zx::time_boot first_stall_boot = vsync_monitor_->current_stall_start_boot();
  EXPECT_GT(first_stall_boot, zx::time_boot(0));

  // A fresh Vsync clears the stalled flag.
  ReportVsync(zx::clock::get_monotonic());
  EXPECT_FALSE(vsync_monitor_->is_vsync_stalled());

  // Because `UpdateStatistics` continues rescheduling `updater_` even when stalled,
  // a subsequent stall is also detected and updates `current_stall_start_boot()`.
  zx::nanosleep(zx::deadline_after(zx::usec(50)));
  ReportVsync(zx::clock::get_monotonic() - zx::sec(15));
  EXPECT_TRUE(test_loop_.RunFor(zx::sec(5)));
  EXPECT_TRUE(vsync_monitor_->is_vsync_stalled());
  EXPECT_EQ(2u, vsync_monitor_->vsync_stalls_count());
  EXPECT_EQ(2u, ReadUintProperty("vsync_stalls"));
  EXPECT_GT(vsync_monitor_->current_stall_start_boot(), first_stall_boot);
}

TEST_F(VsyncMonitorTest, StallNotDetectedWhileVsyncNotExpected) {
  vsync_monitor_->SetMonotonicClockForTesting([this] { return test_loop_.Now(); });
  ASSERT_EQ(ZX_OK, vsync_monitor_->Initialize().status_value());
  EXPECT_TRUE(vsync_monitor_->is_vsync_expected());
  EXPECT_TRUE(ReadProperty<inspect::BoolPropertyValue>("vsync_expected").value());

  vsync_monitor_->SetVsyncExpected(false);
  EXPECT_FALSE(vsync_monitor_->is_vsync_expected());
  EXPECT_FALSE(ReadProperty<inspect::BoolPropertyValue>("vsync_expected").value());

  // Advancing 30s should not fire any periodic updater task or report a stall.
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(30)));
  EXPECT_FALSE(vsync_monitor_->is_vsync_stalled());
  EXPECT_EQ(0u, vsync_monitor_->vsync_stalls_count());
  EXPECT_EQ(0u, ReadUintProperty("vsync_stalls"));
}

TEST_F(VsyncMonitorTest, StallBaselineResetsWhenVsyncExpectedAgain) {
  vsync_monitor_->SetMonotonicClockForTesting([this] { return test_loop_.Now(); });
  ASSERT_EQ(ZX_OK, vsync_monitor_->Initialize().status_value());

  // Advance past virtual time 0 so ReportVsync() records a non-zero timestamp.
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(1)));
  ReportVsync(test_loop_.Now());
  vsync_monitor_->SetVsyncExpected(false);
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(30)));
  EXPECT_EQ(0u, vsync_monitor_->vsync_stalls_count());

  // Resume: stall baseline resets to now. After 9s (under the 10s threshold),
  // no stall should be detected even though the last VSync was 39s ago.
  vsync_monitor_->SetVsyncExpected(true);
  EXPECT_TRUE(vsync_monitor_->is_vsync_expected());
  EXPECT_TRUE(test_loop_.RunFor(zx::sec(9)));
  EXPECT_FALSE(vsync_monitor_->is_vsync_stalled());
  EXPECT_EQ(0u, vsync_monitor_->vsync_stalls_count());

  // Polls run every 5s (at t+5s, t+10s, t+15s); advance 6s more (total 15s
  // since resume) so a poll fires strictly past the 10s stall threshold.
  EXPECT_TRUE(test_loop_.RunFor(zx::sec(6)));
  EXPECT_TRUE(vsync_monitor_->is_vsync_stalled());
  EXPECT_EQ(1u, vsync_monitor_->vsync_stalls_count());
  EXPECT_EQ(1u, ReadUintProperty("vsync_stalls"));
}

TEST_F(VsyncMonitorTest, StallBaselineUsesVsyncAfterResume) {
  vsync_monitor_->SetMonotonicClockForTesting([this] { return test_loop_.Now(); });
  ASSERT_EQ(ZX_OK, vsync_monitor_->Initialize().status_value());

  vsync_monitor_->SetVsyncExpected(false);
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(30)));

  // Resume at t=30s; periodic polls run at t=35s, 40s, 45s, 50s.
  vsync_monitor_->SetVsyncExpected(true);
  EXPECT_TRUE(test_loop_.RunFor(zx::sec(6)));
  // Report a VSync at t=36s.
  ReportVsync(test_loop_.Now());

  // At t=45s (15s after resume, but only 9s after the t=36s VSync), the poll
  // must use the t=36s VSync as the baseline and not report a stall.
  EXPECT_TRUE(test_loop_.RunFor(zx::sec(9)));
  EXPECT_FALSE(vsync_monitor_->is_vsync_stalled());
  EXPECT_EQ(0u, vsync_monitor_->vsync_stalls_count());

  // On the poll after t=46s (at t=50s, 14s after the t=36s VSync), the stall
  // must be detected.
  EXPECT_TRUE(test_loop_.RunFor(zx::sec(5)));
  EXPECT_TRUE(vsync_monitor_->is_vsync_stalled());
  EXPECT_EQ(1u, vsync_monitor_->vsync_stalls_count());
  EXPECT_EQ(1u, ReadUintProperty("vsync_stalls"));
}

TEST_F(VsyncMonitorTest, IntervalAcrossPauseNotRecorded) {
  vsync_monitor_->SetMonotonicClockForTesting([this] { return test_loop_.Now(); });
  ASSERT_EQ(ZX_OK, vsync_monitor_->Initialize().status_value());

  zx::time_monotonic t = zx::time_monotonic(zx::sec(1).get());
  ReportVsync(t);
  vsync_monitor_->SetVsyncExpected(false);
  vsync_monitor_->SetVsyncExpected(true);

  // First VSync after resume spans a 30s pause; it must not pollute histograms.
  t += zx::sec(30);
  ReportVsync(t);
  EXPECT_EQ(0u, TotalCount(ReadVsyncFrequencyHistogram()));
  EXPECT_EQ(0, TotalCount(ReadVsyncJitterHistogram()));

  // Subsequent VSync at 60 Hz is recorded normally.
  t += kVsyncInterval60Hz;
  ReportVsync(t);
  EXPECT_EQ(1u, TotalCount(ReadVsyncFrequencyHistogram()));
  EXPECT_EQ(1u, BucketCount(ReadVsyncFrequencyHistogram(), 60));
}

TEST_F(VsyncMonitorTest, PauseClearsActiveStallAndResumingCountsSubsequentStall) {
  vsync_monitor_->SetMonotonicClockForTesting([this] { return test_loop_.Now(); });
  ASSERT_EQ(ZX_OK, vsync_monitor_->Initialize().status_value());

  // Enter stall (> 10s without VSync; polls at 5s, 10s, 15s).
  EXPECT_TRUE(test_loop_.RunFor(zx::sec(15)));
  EXPECT_TRUE(vsync_monitor_->is_vsync_stalled());
  EXPECT_EQ(1u, vsync_monitor_->vsync_stalls_count());

  // Pausing clears the active stalled state.
  vsync_monitor_->SetVsyncExpected(false);
  EXPECT_FALSE(vsync_monitor_->is_vsync_stalled());
  EXPECT_EQ(1u, vsync_monitor_->vsync_stalls_count());

  // Resuming and exceeding the stall threshold again counts a second stall.
  vsync_monitor_->SetVsyncExpected(true);
  EXPECT_TRUE(test_loop_.RunFor(zx::sec(15)));
  EXPECT_TRUE(vsync_monitor_->is_vsync_stalled());
  EXPECT_EQ(2u, vsync_monitor_->vsync_stalls_count());
  EXPECT_EQ(2u, ReadUintProperty("vsync_stalls"));
}

TEST_F(VsyncMonitorTest, RedundantSetVsyncExpectedTrueDoesNotResetStallOrHistogramBaseline) {
  vsync_monitor_->SetMonotonicClockForTesting([this] { return test_loop_.Now(); });
  ASSERT_EQ(ZX_OK, vsync_monitor_->Initialize().status_value());

  zx::time_monotonic t = test_loop_.Now() + zx::sec(1);
  ReportVsync(t);

  // Redundant SetVsyncExpected(true) must not drop the histogram predecessor.
  vsync_monitor_->SetVsyncExpected(true);
  t += kVsyncInterval60Hz;
  ReportVsync(t);
  EXPECT_EQ(1u, TotalCount(ReadVsyncFrequencyHistogram()));

  // Advance 8s, call SetVsyncExpected(true) redundantly, then advance 7s more
  // (total 15s since the last VSync at ~t0+1s). Because the baseline was not
  // reset, the 15s poll must detect a stall.
  EXPECT_TRUE(test_loop_.RunFor(zx::sec(8)));
  vsync_monitor_->SetVsyncExpected(true);
  EXPECT_TRUE(test_loop_.RunFor(zx::sec(7)));
  EXPECT_TRUE(vsync_monitor_->is_vsync_stalled());
  EXPECT_EQ(1u, vsync_monitor_->vsync_stalls_count());
}

TEST_F(VsyncMonitorTest, SetVsyncExpectedFalseBeforeInitializeDoesNotScheduleUpdater) {
  vsync_monitor_->SetMonotonicClockForTesting([this] { return test_loop_.Now(); });
  vsync_monitor_->SetVsyncExpected(false);
  ASSERT_EQ(ZX_OK, vsync_monitor_->Initialize().status_value());
  EXPECT_FALSE(vsync_monitor_->is_vsync_expected());
  EXPECT_FALSE(ReadProperty<inspect::BoolPropertyValue>("vsync_expected").value());

  // Advancing past kVsyncStallThreshold must not fire any updater or stall.
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(30)));
  EXPECT_FALSE(vsync_monitor_->is_vsync_stalled());
  EXPECT_EQ(0u, vsync_monitor_->vsync_stalls_count());

  // Enabling expectation after Initialize() starts stall detection.
  vsync_monitor_->SetVsyncExpected(true);
  EXPECT_TRUE(test_loop_.RunFor(zx::sec(15)));
  EXPECT_TRUE(vsync_monitor_->is_vsync_stalled());
  EXPECT_EQ(1u, vsync_monitor_->vsync_stalls_count());
}

TEST_F(VsyncMonitorTest, LatchStallDetectedWhileVsyncPaused) {
  vsync_monitor_->SetMonotonicClockForTesting([this] { return test_loop_.Now(); });
  vsync_monitor_->SetVsyncExpected(false);
  ASSERT_EQ(ZX_OK, vsync_monitor_->Initialize().status_value());

  // No timers armed while idle.
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(30)));
  EXPECT_EQ(0u, vsync_monitor_->latch_stalls_count());
  EXPECT_FALSE(vsync_monitor_->has_stalled_latch());

  // Submitting a config that latches promptly triggers at most one <= 10s
  // trailing check (lazy disarming) with zero stalls, then leaves zero timers.
  constexpr display::DisplayId kDisplayId(1);
  vsync_monitor_->OnConfigSubmitted(kDisplayId, display::DriverConfigStamp(1));
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(2)));
  vsync_monitor_->OnConfigLatched(kDisplayId, display::DriverConfigStamp(1));
  EXPECT_TRUE(test_loop_.RunFor(zx::sec(8)));
  EXPECT_EQ(0u, vsync_monitor_->latch_stalls_count());
  EXPECT_EQ(0u, ReadUintProperty("latch_stalls"));
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(30)));

  // Submitting a config that never latches triggers a stall at 10s even while
  // VSync ticks are disabled, and a newer submission does not reset the timer.
  vsync_monitor_->OnConfigSubmitted(kDisplayId, display::DriverConfigStamp(2));
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(5)));
  vsync_monitor_->OnConfigSubmitted(kDisplayId, display::DriverConfigStamp(3));
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(4)));
  EXPECT_EQ(0u, vsync_monitor_->latch_stalls_count());

  EXPECT_TRUE(test_loop_.RunFor(zx::sec(1)));
  EXPECT_TRUE(vsync_monitor_->has_stalled_latch());
  EXPECT_EQ(1u, vsync_monitor_->latch_stalls_count());
  EXPECT_EQ(1u, ReadUintProperty("latch_stalls"));

  // No further timers fire while already stalled.
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(30)));
  EXPECT_EQ(1u, vsync_monitor_->latch_stalls_count());

  // Latching the latest config clears the stalled state and leaves zero timers.
  vsync_monitor_->OnConfigLatched(kDisplayId, display::DriverConfigStamp(3));
  EXPECT_FALSE(vsync_monitor_->has_stalled_latch());
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(30)));
}

TEST_F(VsyncMonitorTest, LatchStallPausedOnPowerOffAndDozeSuspendAndClearedOnRemove) {
  vsync_monitor_->SetMonotonicClockForTesting([this] { return test_loop_.Now(); });
  vsync_monitor_->SetVsyncExpected(false);
  ASSERT_EQ(ZX_OK, vsync_monitor_->Initialize().status_value());

  constexpr display::DisplayId kDisplay1(1);
  constexpr display::DisplayId kDisplay2(2);

  // Powering off pauses latch stall tracking (without losing pending stamps)
  // and does not fire timers while off, even for configs submitted while off.
  vsync_monitor_->OnConfigSubmitted(kDisplay1, display::DriverConfigStamp(1));
  vsync_monitor_->OnDisplayPowerModeChanged(kDisplay1, display::PowerMode::kOff);
  vsync_monitor_->OnConfigSubmitted(kDisplay1, display::DriverConfigStamp(2));
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(20)));
  EXPECT_EQ(0u, vsync_monitor_->latch_stalls_count());
  EXPECT_FALSE(vsync_monitor_->has_stalled_latch());

  // Returning to `kOn` arms a fresh 10 s window for the unlatched config
  // submitted while off (without needing a new CommitConfig).
  vsync_monitor_->OnDisplayPowerModeChanged(kDisplay1, display::PowerMode::kOn);
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(9)));
  EXPECT_EQ(0u, vsync_monitor_->latch_stalls_count());
  EXPECT_TRUE(test_loop_.RunFor(zx::sec(1)));
  EXPECT_TRUE(vsync_monitor_->has_stalled_latch());
  EXPECT_EQ(1u, vsync_monitor_->latch_stalls_count());

  // Transitioning an already-stalled display into `kDozeSuspend` clears the
  // stalled state and pauses the checker until returning to an active mode.
  vsync_monitor_->OnDisplayPowerModeChanged(kDisplay1, display::PowerMode::kDozeSuspend);
  EXPECT_FALSE(vsync_monitor_->has_stalled_latch());
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(20)));
  EXPECT_EQ(1u, vsync_monitor_->latch_stalls_count());

  // Returning to `kDoze` re-arms a fresh window; latching clears pending state
  // and leaves at most one trailing check before returning to zero timers.
  vsync_monitor_->OnDisplayPowerModeChanged(kDisplay1, display::PowerMode::kDoze);
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(5)));
  vsync_monitor_->OnConfigLatched(kDisplay1, display::DriverConfigStamp(2));
  EXPECT_TRUE(test_loop_.RunFor(zx::sec(5)));
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(20)));
  EXPECT_EQ(1u, vsync_monitor_->latch_stalls_count());

  // Transitioning an already-stalled display to `kOff` also clears the stall.
  vsync_monitor_->OnConfigSubmitted(kDisplay1, display::DriverConfigStamp(3));
  EXPECT_TRUE(test_loop_.RunFor(zx::sec(10)));
  EXPECT_TRUE(vsync_monitor_->has_stalled_latch());
  EXPECT_EQ(2u, vsync_monitor_->latch_stalls_count());
  vsync_monitor_->OnDisplayPowerModeChanged(kDisplay1, display::PowerMode::kOff);
  EXPECT_FALSE(vsync_monitor_->has_stalled_latch());
  vsync_monitor_->OnConfigLatched(kDisplay1, display::DriverConfigStamp(3));
  vsync_monitor_->OnDisplayPowerModeChanged(kDisplay1, display::PowerMode::kOn);
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(20)));
  EXPECT_EQ(2u, vsync_monitor_->latch_stalls_count());

  // Removing an already-stalled display clears its stall and pending state.
  vsync_monitor_->OnConfigSubmitted(kDisplay2, display::DriverConfigStamp(4));
  EXPECT_TRUE(test_loop_.RunFor(zx::sec(10)));
  EXPECT_TRUE(vsync_monitor_->has_stalled_latch());
  EXPECT_EQ(3u, vsync_monitor_->latch_stalls_count());
  vsync_monitor_->OnDisplayRemoved(kDisplay2);
  EXPECT_FALSE(vsync_monitor_->has_stalled_latch());
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(20)));
  EXPECT_EQ(3u, vsync_monitor_->latch_stalls_count());
}

TEST_F(VsyncMonitorTest, LatchStallPartialProgressResetsWindowAndClearsStall) {
  vsync_monitor_->SetMonotonicClockForTesting([this] { return test_loop_.Now(); });
  vsync_monitor_->SetVsyncExpected(false);
  ASSERT_EQ(ZX_OK, vsync_monitor_->Initialize().status_value());

  constexpr display::DisplayId kDisplayId(1);
  vsync_monitor_->OnConfigSubmitted(kDisplayId, display::DriverConfigStamp(1));
  vsync_monitor_->OnConfigSubmitted(kDisplayId, display::DriverConfigStamp(2));

  EXPECT_TRUE(test_loop_.RunFor(zx::sec(10)));
  EXPECT_TRUE(vsync_monitor_->has_stalled_latch());
  EXPECT_EQ(1u, vsync_monitor_->latch_stalls_count());

  // Latching stamp 1 (< latest submitted stamp 2) clears the stalled state and
  // gives stamp 2 a fresh 10 s window.
  vsync_monitor_->OnConfigLatched(kDisplayId, display::DriverConfigStamp(1));
  EXPECT_FALSE(vsync_monitor_->has_stalled_latch());
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(9)));
  EXPECT_EQ(1u, vsync_monitor_->latch_stalls_count());

  EXPECT_TRUE(test_loop_.RunFor(zx::sec(1)));
  EXPECT_TRUE(vsync_monitor_->has_stalled_latch());
  EXPECT_EQ(2u, vsync_monitor_->latch_stalls_count());

  vsync_monitor_->OnConfigLatched(kDisplayId, display::DriverConfigStamp(2));
  EXPECT_FALSE(vsync_monitor_->has_stalled_latch());
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(30)));
}

TEST_F(VsyncMonitorTest, LatchStallConcurrentMultiDisplayStaggeredDeadlines) {
  vsync_monitor_->SetMonotonicClockForTesting([this] { return test_loop_.Now(); });
  vsync_monitor_->SetVsyncExpected(false);
  ASSERT_EQ(ZX_OK, vsync_monitor_->Initialize().status_value());

  constexpr display::DisplayId kDisplay1(1);
  constexpr display::DisplayId kDisplay2(2);

  // Display 1 submits at t=0; display 2 submits at t=4s.
  vsync_monitor_->OnConfigSubmitted(kDisplay1, display::DriverConfigStamp(1));
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(4)));
  vsync_monitor_->OnConfigSubmitted(kDisplay2, display::DriverConfigStamp(2));

  // At t=10s, only display 1 stalls; checker re-arms for display 2 at t=14s.
  EXPECT_TRUE(test_loop_.RunFor(zx::sec(6)));
  EXPECT_TRUE(vsync_monitor_->has_stalled_latch());
  EXPECT_EQ(1u, vsync_monitor_->latch_stalls_count());

  EXPECT_FALSE(test_loop_.RunFor(zx::sec(3)));
  EXPECT_EQ(1u, vsync_monitor_->latch_stalls_count());

  // At t=14s, display 2 stalls while already-stalled display 1 is skipped.
  EXPECT_TRUE(test_loop_.RunFor(zx::sec(1)));
  EXPECT_EQ(2u, vsync_monitor_->latch_stalls_count());
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(20)));
  EXPECT_EQ(2u, vsync_monitor_->latch_stalls_count());

  // Clearing display 1 still leaves display 2 stalled until display 2 latches.
  vsync_monitor_->OnConfigLatched(kDisplay1, display::DriverConfigStamp(1));
  EXPECT_TRUE(vsync_monitor_->has_stalled_latch());
  vsync_monitor_->OnConfigLatched(kDisplay2, display::DriverConfigStamp(2));
  EXPECT_FALSE(vsync_monitor_->has_stalled_latch());
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(20)));
}

TEST_F(VsyncMonitorTest, LatchStallPausedDisplaySkippedWhileOtherDisplayStalls) {
  vsync_monitor_->SetMonotonicClockForTesting([this] { return test_loop_.Now(); });
  vsync_monitor_->SetVsyncExpected(false);
  ASSERT_EQ(ZX_OK, vsync_monitor_->Initialize().status_value());

  constexpr display::DisplayId kDisplay1(1);
  constexpr display::DisplayId kDisplay2(2);

  // Submit on display 1, power it kOff, and run 15s (zero timers / zero stalls).
  vsync_monitor_->OnConfigSubmitted(kDisplay1, display::DriverConfigStamp(1));
  vsync_monitor_->OnDisplayPowerModeChanged(kDisplay1, display::PowerMode::kOff);
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(15)));
  EXPECT_EQ(0u, vsync_monitor_->latch_stalls_count());

  // Submit on display 2 and run 10s: only display 2 stalls; paused display 1
  // must be skipped in CheckLatchStalls().
  vsync_monitor_->OnConfigSubmitted(kDisplay2, display::DriverConfigStamp(2));
  EXPECT_TRUE(test_loop_.RunFor(zx::sec(10)));
  EXPECT_EQ(1u, vsync_monitor_->latch_stalls_count());

  // Power display 1 kOn: it must stall only after a fresh 10s window.
  vsync_monitor_->OnDisplayPowerModeChanged(kDisplay1, display::PowerMode::kOn);
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(9)));
  EXPECT_EQ(1u, vsync_monitor_->latch_stalls_count());
  EXPECT_TRUE(test_loop_.RunFor(zx::sec(1)));
  EXPECT_EQ(2u, vsync_monitor_->latch_stalls_count());
}

TEST_F(VsyncMonitorTest, LatchStallRedundantPowerOnDoesNotPostponeStall) {
  vsync_monitor_->SetMonotonicClockForTesting([this] { return test_loop_.Now(); });
  vsync_monitor_->SetVsyncExpected(false);
  ASSERT_EQ(ZX_OK, vsync_monitor_->Initialize().status_value());

  constexpr display::DisplayId kDisplayId(1);
  vsync_monitor_->OnConfigSubmitted(kDisplayId, display::DriverConfigStamp(1));
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(5)));

  // Calling kOn on an already-on display must not reset wait_start_mono.
  vsync_monitor_->OnDisplayPowerModeChanged(kDisplayId, display::PowerMode::kOn);
  EXPECT_TRUE(test_loop_.RunFor(zx::sec(5)));
  EXPECT_TRUE(vsync_monitor_->has_stalled_latch());
  EXPECT_EQ(1u, vsync_monitor_->latch_stalls_count());
}

TEST_F(VsyncMonitorTest, LatchStallLazyDisarmAcrossActiveFramesAndImmediateCancelOnRemove) {
  vsync_monitor_->SetMonotonicClockForTesting([this] { return test_loop_.Now(); });
  vsync_monitor_->SetVsyncExpected(false);
  ASSERT_EQ(ZX_OK, vsync_monitor_->Initialize().status_value());

  constexpr display::DisplayId kDisplayId(1);
  // Present 10 frames over 1s (100ms apart): timer stays armed at t=10s
  // without firing early or churning on each frame.
  for (uint64_t i = 1; i <= 10; ++i) {
    vsync_monitor_->OnConfigSubmitted(kDisplayId, display::DriverConfigStamp(i));
    EXPECT_FALSE(test_loop_.RunFor(zx::msec(50)));
    vsync_monitor_->OnConfigLatched(kDisplayId, display::DriverConfigStamp(i));
    EXPECT_FALSE(test_loop_.RunFor(zx::msec(50)));
  }
  // No task fires before t=10s; one trailing check fires at t=10s with 0 stalls
  // and leaves zero timers armed thereafter.
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(8)));
  EXPECT_TRUE(test_loop_.RunFor(zx::sec(1)));
  EXPECT_EQ(0u, vsync_monitor_->latch_stalls_count());
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(30)));

  // Removing a display with an active (non-stalled) pending latch cancels the
  // timer immediately when no other active pending latches remain.
  vsync_monitor_->OnConfigSubmitted(kDisplayId, display::DriverConfigStamp(11));
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(2)));
  vsync_monitor_->OnDisplayRemoved(kDisplayId);
  EXPECT_FALSE(test_loop_.RunFor(zx::sec(30)));
  EXPECT_EQ(0u, vsync_monitor_->latch_stalls_count());
}

}  // namespace

}  // namespace display_coordinator
