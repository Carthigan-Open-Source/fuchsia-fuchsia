// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/display/vsync_interval_estimator.h"

#include <lib/zx/time.h>

#include <cstdint>
#include <limits>
#include <optional>

#include <gtest/gtest.h>

#include "src/ui/scenic/lib/display/fixed_rate_vsync_estimator.h"
#include "src/ui/scenic/lib/display/vrr_vsync_estimator.h"

namespace display::test {
namespace {

TEST(DivideRoundHalfUpTest, RoundsHalfUpWithoutOverflow) {
  // Exact division.
  EXPECT_EQ(VrrVsyncEstimator::DivideRoundHalfUp(10, 5), 2);

  // Even-divisor half ties.
  EXPECT_EQ(VrrVsyncEstimator::DivideRoundHalfUp(3, 2), 2);
  EXPECT_EQ(VrrVsyncEstimator::DivideRoundHalfUp(14, 10), 1);
  EXPECT_EQ(VrrVsyncEstimator::DivideRoundHalfUp(15, 10), 2);

  // Odd-divisor midpoints.
  EXPECT_EQ(VrrVsyncEstimator::DivideRoundHalfUp(1, 3), 0);
  EXPECT_EQ(VrrVsyncEstimator::DivideRoundHalfUp(2, 3), 1);

  // `INT64_MAX` overflow boundaries.
  constexpr int64_t kMax = std::numeric_limits<int64_t>::max();
  EXPECT_EQ(VrrVsyncEstimator::DivideRoundHalfUp(kMax, 1), kMax);
  EXPECT_EQ(VrrVsyncEstimator::DivideRoundHalfUp(kMax, 2), (kMax / 2) + 1);
  EXPECT_EQ(VrrVsyncEstimator::DivideRoundHalfUp(kMax - 1, kMax), 1);
  EXPECT_EQ(VrrVsyncEstimator::DivideRoundHalfUp(1, kMax), 0);
}

TEST(FixedRateVsyncEstimatorTest, AcceptsEmpiricalPeriodAndEnforcesBounds) {
  constexpr zx::duration kCurrentInterval = zx::nsec(16'666'667);  // 60Hz nominal
  FixedRateVsyncEstimator estimator;

  // Empirical deltas within `[kMinimumVsyncInterval, kMaximumVsyncInterval)` pass through as-is.
  EXPECT_EQ(estimator.EstimateInterval(zx::msec(17), kCurrentInterval), zx::msec(17));
  EXPECT_EQ(
      estimator.EstimateInterval(FixedRateVsyncEstimator::kMinimumVsyncInterval, kCurrentInterval),
      FixedRateVsyncEstimator::kMinimumVsyncInterval);
  EXPECT_EQ(estimator.EstimateInterval(FixedRateVsyncEstimator::kMaximumVsyncInterval - zx::nsec(1),
                                       kCurrentInterval),
            FixedRateVsyncEstimator::kMaximumVsyncInterval - zx::nsec(1));

  // Idle gaps (`>= kMaximumVsyncInterval`) and negative deltas are ignored.
  EXPECT_EQ(
      estimator.EstimateInterval(FixedRateVsyncEstimator::kMaximumVsyncInterval, kCurrentInterval),
      std::nullopt);
  EXPECT_EQ(estimator.EstimateInterval(
                FixedRateVsyncEstimator::kMaximumVsyncInterval + zx::msec(50), kCurrentInterval),
            std::nullopt);
  EXPECT_EQ(estimator.EstimateInterval(-zx::nsec(1), kCurrentInterval), std::nullopt);
  EXPECT_EQ(estimator.EstimateInterval(-zx::msec(5), kCurrentInterval), std::nullopt);

  // Zero and sub-minimum deltas are clamped below to `kMinimumVsyncInterval`.
  EXPECT_EQ(estimator.EstimateInterval(zx::duration(0), kCurrentInterval),
            FixedRateVsyncEstimator::kMinimumVsyncInterval);
  EXPECT_EQ(estimator.EstimateInterval(zx::usec(500), kCurrentInterval),
            FixedRateVsyncEstimator::kMinimumVsyncInterval);
}

TEST(VrrVsyncEstimatorTest, NormalizesBoundedHarmonicsAndTracksDrift) {
  constexpr zx::duration kNominalTe = zx::usec(4167);  // ~240Hz TE
  constexpr zx::duration kDriftedTe = zx::usec(4250);  // +2% drift
  VrrVsyncEstimator estimator(kNominalTe);

  // 1x, 2x (120Hz), and 4x (60Hz) VRR frame spacing normalize to `kDriftedTe`.
  EXPECT_EQ(estimator.EstimateInterval(kDriftedTe, kNominalTe), kDriftedTe);
  EXPECT_EQ(estimator.EstimateInterval(kDriftedTe * 2, kNominalTe), kDriftedTe);
  EXPECT_EQ(estimator.EstimateInterval(kDriftedTe * 4, kNominalTe), kDriftedTe);

  // Maximum harmonic multiple (`16x`) at a distinct drifted period (`4300us`) is accepted.
  constexpr zx::duration kFurtherDriftedTe = zx::usec(4300);
  EXPECT_EQ(estimator.EstimateInterval(kFurtherDriftedTe * VrrVsyncEstimator::kMaxHarmonicMultiple,
                                       kDriftedTe),
            kFurtherDriftedTe);

  // Multiples above `kMaxHarmonicMultiple` (`17x` idle gaps) are rejected.
  EXPECT_EQ(estimator.EstimateInterval(kDriftedTe * (VrrVsyncEstimator::kMaxHarmonicMultiple + 1),
                                       kDriftedTe),
            std::nullopt);
  EXPECT_EQ(
      estimator.EstimateInterval(kFurtherDriftedTe * (VrrVsyncEstimator::kMaxHarmonicMultiple + 1),
                                 kFurtherDriftedTe),
      std::nullopt);
}

TEST(VrrVsyncEstimatorTest, RejectsAmbiguousResidualsAndOutOfRangeCandidates) {
  constexpr zx::duration kNominalTe = zx::msec(4);
  VrrVsyncEstimator estimator(kNominalTe);

  // Residual rejection with an in-band candidate:
  // - `10ms` -> `k = 3`, `residual = 2ms > 1.5ms`, `candidate = 3.333ms` (within +/-20%
  // `[3.2, 4.8]`)
  // - `14ms` -> `k = 4`, `residual = 2ms > 1.5ms`, `candidate = 3.5ms` (within +/-20%)
  // - `13.5ms + 1ns` -> `k = 3`, `residual = 1.5ms + 1ns > 1.5ms`, `candidate = 4.5ms` (in-band)
  EXPECT_EQ(estimator.EstimateInterval(zx::msec(10), kNominalTe), std::nullopt);
  EXPECT_EQ(estimator.EstimateInterval(zx::msec(14), kNominalTe), std::nullopt);
  EXPECT_EQ(estimator.EstimateInterval(zx::usec(13'500) + zx::nsec(1), kNominalTe), std::nullopt);

  // Inclusive acceptance at `residual == max_residual` (`13.5ms`: `k = 3`, `residual = 1.5ms`,
  // `candidate = 4.5ms`), `-20%` (`3.2ms`), and `+20%` (`4.8ms`).
  EXPECT_EQ(estimator.EstimateInterval(zx::usec(13'500), kNominalTe), zx::usec(4'500));
  EXPECT_EQ(estimator.EstimateInterval(zx::usec(3'200), kNominalTe), zx::usec(3'200));
  EXPECT_EQ(estimator.EstimateInterval(zx::usec(4'800), kNominalTe), zx::usec(4'800));

  // Candidates outside +/-20% of nominal (`[3.2ms, 4.8ms]`) are rejected even with valid residuals.
  EXPECT_EQ(estimator.EstimateInterval(zx::msec(3), kNominalTe), std::nullopt);
  EXPECT_EQ(estimator.EstimateInterval(zx::usec(3'200) - zx::nsec(1), kNominalTe), std::nullopt);
  EXPECT_EQ(estimator.EstimateInterval(zx::msec(5), kNominalTe), std::nullopt);
  EXPECT_EQ(estimator.EstimateInterval(zx::usec(4'800) + zx::nsec(1), kNominalTe), std::nullopt);

  // Sub-half-period (`k == 0`), non-positive delta, non-positive `current_vsync_interval`, and
  // non-positive `nominal_vsync_period` are rejected.
  EXPECT_EQ(estimator.EstimateInterval(zx::msec(1), kNominalTe), std::nullopt);
  EXPECT_EQ(estimator.EstimateInterval(zx::duration(0), kNominalTe), std::nullopt);
  EXPECT_EQ(estimator.EstimateInterval(-zx::msec(4), kNominalTe), std::nullopt);
  EXPECT_EQ(estimator.EstimateInterval(zx::msec(4), zx::duration(0)), std::nullopt);
  EXPECT_EQ(estimator.EstimateInterval(zx::msec(4), -zx::msec(4)), std::nullopt);

  VrrVsyncEstimator disabled_zero(zx::duration(0));
  EXPECT_EQ(disabled_zero.EstimateInterval(zx::msec(4), kNominalTe), std::nullopt);
  VrrVsyncEstimator disabled_negative(-kNominalTe);
  EXPECT_EQ(disabled_negative.EstimateInterval(zx::msec(4), kNominalTe), std::nullopt);
}

}  // namespace
}  // namespace display::test
