// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/display/vrr_vsync_estimator.h"

#include <lib/syslog/cpp/macros.h>

#include <algorithm>

namespace display {

// static
int64_t VrrVsyncEstimator::DivideRoundHalfUp(int64_t dividend, int64_t divisor) {
  FX_DCHECK(dividend > 0);
  FX_DCHECK(divisor > 0);
  const int64_t quotient = dividend / divisor;
  const int64_t remainder = dividend % divisor;
  return quotient + (remainder >= (divisor - remainder) ? 1 : 0);
}

VrrVsyncEstimator::VrrVsyncEstimator(zx::duration nominal_vsync_period)
    : nominal_vsync_period_(nominal_vsync_period) {}

std::optional<zx::duration> VrrVsyncEstimator::EstimateInterval(
    zx::duration time_since_last_vsync, zx::duration current_vsync_interval) {
  if (time_since_last_vsync <= zx::duration(0) || current_vsync_interval <= zx::duration(0) ||
      nominal_vsync_period_ <= zx::duration(0)) {
    return std::nullopt;
  }

  const int64_t k = DivideRoundHalfUp(time_since_last_vsync.get(), current_vsync_interval.get());
  if (k < 1 || k > kMaxHarmonicMultiple) {
    return std::nullopt;
  }

  const int64_t remainder = time_since_last_vsync.get() % current_vsync_interval.get();
  const int64_t residual = std::min(remainder, current_vsync_interval.get() - remainder);
  const int64_t max_residual =
      (current_vsync_interval.get() / 4) + (current_vsync_interval.get() / 8);
  if (residual > max_residual) {
    return std::nullopt;
  }

  const zx::duration candidate_interval(DivideRoundHalfUp(time_since_last_vsync.get(), k));
  const zx::duration min_allowed_interval =
      std::max(zx::duration(1), nominal_vsync_period_ - (nominal_vsync_period_ / 5));
  const zx::duration max_allowed_interval = nominal_vsync_period_ + (nominal_vsync_period_ / 5);
  if (candidate_interval < min_allowed_interval || candidate_interval > max_allowed_interval) {
    return std::nullopt;
  }

  return candidate_interval;
}

}  // namespace display
