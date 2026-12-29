// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/display/fixed_rate_vsync_estimator.h"

#include <algorithm>

namespace display {

std::optional<zx::duration> FixedRateVsyncEstimator::EstimateInterval(
    zx::duration time_since_last_vsync, zx::duration current_vsync_interval) {
  if (time_since_last_vsync >= zx::duration(0) && time_since_last_vsync < kMaximumVsyncInterval) {
    return std::max(kMinimumVsyncInterval, time_since_last_vsync);
  }
  return std::nullopt;
}

}  // namespace display
