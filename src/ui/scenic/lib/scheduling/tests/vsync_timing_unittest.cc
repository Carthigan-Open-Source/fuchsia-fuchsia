// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/scheduling/vsync_timing.h"

#include <gtest/gtest.h>

namespace scheduling::test {
namespace {

TEST(VsyncTimingTest, DefaultsTo60HzIntervalAndZeroTimestamp) {
  VsyncTiming timing;
  EXPECT_EQ(timing.last_vsync_time(), zx::time(0));
  EXPECT_EQ(timing.vsync_interval(), zx::nsec(16'666'667));
  EXPECT_EQ(timing.min_frame_interval(), zx::nsec(16'666'667));
}

TEST(VsyncTimingTest, UpdatesIntervalImmediatelyWithoutSmoothingLag) {
  VsyncTiming timing;

  timing.set_vsync_interval(zx::nsec(8'489'396));
  EXPECT_EQ(timing.vsync_interval(), zx::nsec(8'489'396));

  timing.set_vsync_interval(zx::nsec(4'244'698));
  EXPECT_EQ(timing.vsync_interval(), zx::nsec(4'244'698));

  timing.set_last_vsync_time(zx::time(500'000'000));
  EXPECT_EQ(timing.last_vsync_time(), zx::time(500'000'000));
  EXPECT_EQ(timing.vsync_interval(), zx::nsec(4'244'698));
}

TEST(VsyncTimingTest, MedianFiltersEmpiricalMeasurementsOnFixedRateDisplays) {
  VsyncTiming timing;
  constexpr zx::duration kTrueOscillatorPeriod = zx::nsec(16'980'000);
  timing.set_vsync_interval(zx::nsec(16'666'666));

  timing.AddVsyncInterval(kTrueOscillatorPeriod);
  timing.AddVsyncInterval(kTrueOscillatorPeriod);
  timing.AddVsyncInterval(kTrueOscillatorPeriod);
  EXPECT_EQ(timing.vsync_interval(), kTrueOscillatorPeriod);

  // Single-frame IRQ delivery jitter (+3ms followed by -3ms) is filtered out by the 5-frame
  // median window.
  timing.AddVsyncInterval(kTrueOscillatorPeriod + zx::msec(3));
  timing.AddVsyncInterval(kTrueOscillatorPeriod - zx::msec(3));
  EXPECT_EQ(timing.vsync_interval(), kTrueOscillatorPeriod);
  EXPECT_EQ(timing.min_frame_interval(), kTrueOscillatorPeriod);
}

TEST(VsyncTimingTest, ScalesMinFrameIntervalByMinVsyncMultiple) {
  VsyncTiming timing;
  timing.set_vsync_interval(zx::nsec(4'000'000));
  timing.set_min_vsync_multiple(2);
  EXPECT_EQ(timing.vsync_interval(), zx::nsec(4'000'000));
  EXPECT_EQ(timing.min_frame_interval(), zx::nsec(8'000'000));

  for (int i = 0; i < 3; ++i) {
    timing.AddVsyncInterval(zx::nsec(4'200'000));
  }
  EXPECT_EQ(timing.vsync_interval(), zx::nsec(4'200'000));
  EXPECT_EQ(timing.min_frame_interval(), zx::nsec(8'400'000));
}

TEST(VsyncTimingTest, MinVsyncMultipleIsOrderIndependent) {
  VsyncTiming timing;
  timing.set_min_vsync_multiple(2);
  timing.set_vsync_interval(zx::msec(4));
  EXPECT_EQ(timing.vsync_interval(), zx::msec(4));
  EXPECT_EQ(timing.min_frame_interval(), zx::msec(8));

  timing.set_min_vsync_multiple(1);
  EXPECT_EQ(timing.min_frame_interval(), zx::msec(4));
}

TEST(VsyncTimingTest, SetVsyncIntervalSeedsMedianWindowAgainstTwoOutliers) {
  VsyncTiming timing;
  constexpr zx::duration kInitialPeriod = zx::msec(5);
  constexpr zx::duration kOutlierPeriod = zx::msec(6);
  timing.set_vsync_interval(kInitialPeriod);

  // Two same-direction outliers leave all 5 seeded slots intact as the median; a third updates it.
  timing.AddVsyncInterval(kOutlierPeriod);
  timing.AddVsyncInterval(kOutlierPeriod);
  EXPECT_EQ(timing.vsync_interval(), kInitialPeriod);
  timing.AddVsyncInterval(kOutlierPeriod);
  EXPECT_EQ(timing.vsync_interval(), kOutlierPeriod);

  // Calling `set_vsync_interval()` after prior `AddVsyncInterval()` drift re-seeds all 5 slots.
  constexpr zx::duration kResetPeriod = zx::msec(4);
  constexpr zx::duration kPostResetOutlier = zx::usec(4'500);
  timing.set_vsync_interval(kResetPeriod);
  EXPECT_EQ(timing.vsync_interval(), kResetPeriod);
  timing.AddVsyncInterval(kPostResetOutlier);
  timing.AddVsyncInterval(kPostResetOutlier);
  EXPECT_EQ(timing.vsync_interval(), kResetPeriod);
  timing.AddVsyncInterval(kPostResetOutlier);
  EXPECT_EQ(timing.vsync_interval(), kPostResetOutlier);
}

}  // namespace
}  // namespace scheduling::test
